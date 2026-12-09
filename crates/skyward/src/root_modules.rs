use skyward_root_modules::{Error, ErrorKind, RootModules};
use skyward_ui::app::{
    RootAccess, RootFailure, RootOperation, RootOutcome, RootReport, RootTask, RootUnavailable,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};

const WAITING_CAPACITY: usize = 8;
const CE_PATH: &str = "/data/user/0";

pub trait AccessProbe: Send + 'static {
    fn check(&mut self) -> RootAccess;
}

pub struct SystemAccess {
    mountinfo: PathBuf,
}

impl SystemAccess {
    pub fn new() -> Self {
        Self::from_mountinfo("/proc/self/mountinfo")
    }

    pub fn from_mountinfo(path: impl Into<PathBuf>) -> Self {
        Self {
            mountinfo: path.into(),
        }
    }
}

impl Default for SystemAccess {
    fn default() -> Self {
        Self::new()
    }
}

impl AccessProbe for SystemAccess {
    fn check(&mut self) -> RootAccess {
        match std::fs::read_to_string(&self.mountinfo) {
            Ok(contents) => match data_mount_read_only(&contents) {
                Ok(Some(read_only)) => RootAccess::Mounted {
                    read_only,
                    ce_unlocked: ce_unlocked(),
                },
                Ok(None) => RootAccess::Unmounted,
                Err(error) => RootAccess::Unknown(error),
            },
            Err(error) => {
                RootAccess::Unknown(format!("read {}: {error}", self.mountinfo.display()))
            }
        }
    }
}

fn data_mount_read_only(contents: &str) -> Result<Option<bool>, String> {
    let mut selected = None;
    let mut saw_mount = false;
    for (line_number, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        saw_mount = true;
        let malformed = || format!("mountinfo line {} is malformed", line_number + 1);
        let fields: Vec<_> = line.split_whitespace().collect();
        let separator = fields
            .iter()
            .position(|field| *field == "-")
            .ok_or_else(malformed)?;
        if separator < 6 || fields.len() != separator + 4 {
            return Err(malformed());
        }
        if fields[0]
            .parse::<u64>()
            .ok()
            .filter(|id| *id != 0)
            .is_none()
            || fields[1].parse::<u64>().is_err()
            || !fields[3].starts_with('/')
            || !fields[4].starts_with('/')
        {
            return Err(malformed());
        }
        let (major, minor) = fields[2].split_once(':').ok_or_else(malformed)?;
        if major.parse::<u32>().is_err() || minor.parse::<u32>().is_err() {
            return Err(malformed());
        }
        let mount_ro = mount_read_only(fields[5]).ok_or_else(malformed)?;
        let super_ro = mount_read_only(fields[separator + 3]).ok_or_else(malformed)?;
        // mountinfo follows mount creation order, as mount::visible does.
        // A later mount on an ancestor hides previously observed submounts.
        match fields[4] {
            "/data" | "/data/adb" => {}
            "/data/adb/modules" if selected.is_some() => {}
            _ => continue,
        }
        selected = Some(mount_ro || super_ro);
    }
    if !saw_mount {
        return Err("mountinfo has no mount records".into());
    }
    Ok(selected)
}

fn mount_read_only(options: &str) -> Option<bool> {
    match (
        options.split(',').any(|option| option == "ro"),
        options.split(',').any(|option| option == "rw"),
    ) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "android")]
fn ce_unlocked() -> bool {
    skyward_crypto::fscrypt::unlocked(std::path::Path::new(CE_PATH)).unwrap_or(false)
}

#[cfg(not(target_os = "android"))]
fn ce_unlocked() -> bool {
    let _ = CE_PATH;
    false
}

#[derive(Debug)]
pub enum SubmitError {
    Full,
    Closed,
}

pub struct Worker {
    sender: Option<SyncSender<RootTask>>,
    worker: skyward_sys::worker::Worker<RootReport>,
    outstanding: Arc<AtomicUsize>,
}

impl Worker {
    pub fn start(store: RootModules, mut probe: impl AccessProbe) -> anyhow::Result<Self> {
        let (sender, receiver) = sync_channel::<RootTask>(WAITING_CAPACITY);
        let worker = skyward_sys::worker::Worker::start("root-modules", move |teller| {
            while let Ok(task) = receiver.recv() {
                let fallback = task.clone();
                let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute(&store, &mut probe, task)
                }))
                .unwrap_or_else(|_| panic_report(fallback, "Root operation panicked"));
                if !teller.tell(report) {
                    break;
                }
            }
        })?;
        Ok(Self {
            sender: Some(sender),
            worker,
            outstanding: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn submit(&mut self, task: RootTask) -> Result<(), SubmitError> {
        let Some(sender) = self.sender.as_ref() else {
            return Err(SubmitError::Closed);
        };
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        match sender.try_send(task) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.outstanding.fetch_sub(1, Ordering::AcqRel);
                Err(SubmitError::Full)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.outstanding.fetch_sub(1, Ordering::AcqRel);
                Err(SubmitError::Closed)
            }
        }
    }

    pub fn fd(&self) -> std::os::fd::RawFd {
        self.worker.fd()
    }

    pub fn take(&mut self) -> Vec<RootReport> {
        let reports = self.worker.events();
        if !reports.is_empty() {
            self.outstanding.fetch_sub(reports.len(), Ordering::AcqRel);
        }
        reports
    }

    pub fn busy(&self) -> bool {
        self.outstanding.load(Ordering::Acquire) > 0
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
    }
}

fn execute(store: &RootModules, probe: &mut impl AccessProbe, task: RootTask) -> RootReport {
    let access = probe.check();
    let result = match &access {
        RootAccess::Unmounted => Err(RootFailure::Unavailable(RootUnavailable::DataUnmounted)),
        RootAccess::Unknown(_) => Err(RootFailure::Unavailable(RootUnavailable::MountUnknown)),
        RootAccess::Mounted { read_only, .. } => {
            if *read_only && !matches!(task.operation, RootOperation::Scan) {
                Err(RootFailure::Backend(Error {
                    kind: ErrorKind::ReadOnly,
                    context: "data mount is read-only".into(),
                    raw_os_error: None,
                    may_have_changed: false,
                }))
            } else {
                run_operation(store, &task.operation)
            }
        }
    };
    RootReport {
        task,
        access,
        result,
    }
}

fn run_operation(
    store: &RootModules,
    operation: &RootOperation,
) -> Result<RootOutcome, RootFailure> {
    let result = match operation {
        RootOperation::Scan => store.scan().map(RootOutcome::Scanned),
        RootOperation::SetEnabled { key, enabled } => {
            store.set_enabled(key, *enabled).map(RootOutcome::Changed)
        }
        RootOperation::MarkRemove { key } => store.mark_remove(key).map(RootOutcome::Changed),
    };
    result.map_err(map_backend_error)
}

fn map_backend_error(error: Error) -> RootFailure {
    if error.may_have_changed {
        return RootFailure::Backend(error);
    }
    let unavailable = match error.kind {
        ErrorKind::RootMissing => Some(RootUnavailable::DirectoryMissing),
        ErrorKind::PermissionDenied => Some(RootUnavailable::PermissionDenied),
        ErrorKind::KeyUnavailable => Some(RootUnavailable::KeyUnavailable),
        _ => None,
    };
    unavailable.map_or(RootFailure::Backend(error), |why| {
        RootFailure::Unavailable(why)
    })
}

fn panic_report(task: RootTask, message: &str) -> RootReport {
    RootReport {
        task,
        access: RootAccess::Unknown(message.to_owned()),
        result: Err(RootFailure::Worker(message.to_owned())),
    }
}

/// Complete a page's request with an observable failure while Root owns storage.
/// Ordinary navigation does not enter this path and accepted Root work stays queued.
pub(crate) fn busy_message(app: &skyward_ui::app::App) -> &'static str {
    app.state.lang.pick([
        "Root 模块操作尚未结束，请稍后重试",
        "Root 模組操作尚未結束，請稍後重試",
        "Root module work is unfinished. Try again shortly",
    ])
}

pub(crate) fn block_effect(
    app: &mut skyward_ui::app::App,
    effect: &skyward_ui::app::Effect,
    now: u64,
) -> bool {
    use skyward_ui::app::{
        BackupEnd, Effect, EraseStop, FsAction, MountFailure, PartKind, PartStop, SkywardEnd,
    };
    let message = busy_message(app).to_owned();
    match effect {
        Effect::OpenData => app.data_failed(message.clone()),
        Effect::Unlock { .. } => app.unlock_failed(message.clone(), now),
        Effect::Install
        | Effect::Sideload
        | Effect::InstallFile(..)
        | Effect::InstallPath(_)
        | Effect::Flash { .. }
        | Effect::InstallSystem { .. } => app.install(
            skyward_install::Event::Finished(skyward_install::Outcome::Failed(
                skyward_install::Failure::Error(message.clone()),
            )),
            now,
        ),
        Effect::FactoryReset | Effect::Wipe(_) => {
            app.erase_started(matches!(effect, Effect::FactoryReset), false, Vec::new());
            app.erase_ended(Err(EraseStop::Closed(message.clone())), now);
        }
        Effect::Filesystem { action, .. } => {
            let kind = match action {
                FsAction::Repair => PartKind::Repair,
                FsAction::Remake(filesystem) => PartKind::Remake(filesystem.clone()),
            };
            app.part_work_started(kind, false);
            app.part_work_ended(Err(PartStop::Failed(message.clone())), now);
        }
        Effect::Backup { place, verify, .. } => {
            app.backup_started(false, *place, *verify);
            app.backup_ended(BackupEnd::Failed(message.clone()), now);
        }
        Effect::Restore { place, .. } => {
            app.backup_started(true, *place, true);
            app.backup_ended(BackupEnd::Failed(message.clone()), now);
        }
        Effect::UpdateSkyward(_) => {
            if app.state.skyward_job.is_some() {
                app.skyward_ended(SkywardEnd::NotWritten(message.clone()), now);
            }
        }
        Effect::Mount(base) | Effect::Unmount(base) => app.mount_failed(MountFailure {
            mounting: matches!(effect, Effect::Mount(_)),
            base: base.clone(),
            detail: message.clone(),
        }),
        Effect::ReadSystems => app.set_systems(Err(message.clone())),
        Effect::SwitchSystem(_) | Effect::RemoveSystem => app.systems_work_failed(&message, now),
        Effect::SetSlot(_) => app.slot_switched(Err(message.clone()), now),
        Effect::Merge => app.set_update(skyward_vab::Standing::Waiting),
        Effect::Reboot(_)
        | Effect::Dismiss
        | Effect::EnterRecovery
        | Effect::Paste { .. }
        | Effect::PasteMany { .. }
        | Effect::Delete(_)
        | Effect::DeleteMany(_)
        | Effect::Relabel
        | Effect::SetMode { .. }
        | Effect::SaveText { .. }
        | Effect::Rename { .. }
        | Effect::DeleteBackup { .. } => {}
        _ => return false,
    }
    app.report(&message, now);
    true
}

#[cfg(test)]
mod tests {
    use super::{AccessProbe, SystemAccess, Worker};
    use skyward_root_modules::RootModules;
    use skyward_ui::app::{
        RootAccess, RootFailure, RootOperation, RootRequestId, RootTask, RootUnavailable,
    };
    use std::fs;

    #[test]
    fn blocked_merge_restores_the_waiting_state_for_retry() {
        use skyward_ui::app::{App, Effect, Screen};
        let mut app = App::new(Screen::Home, 400, 800, 1.0);
        app.set_update(skyward_vab::Standing::Merging(0.0));
        assert!(super::block_effect(&mut app, &Effect::Merge, 10));
        assert_eq!(app.state.update, skyward_vab::Standing::Waiting);
        assert_eq!(app.screen(), Screen::Home);
    }

    #[test]
    fn root_conflict_finishes_data_opening_instead_of_leaving_it_pending() {
        use skyward_ui::app::{App, Data, Effect, Screen};
        let mut app = App::new(Screen::Decrypt, 400, 800, 1.0);
        assert_eq!(app.arrive(), vec![Effect::OpenData]);
        assert_eq!(app.state.data, Data::Opening);
        assert!(super::block_effect(&mut app, &Effect::OpenData, 10));
        assert!(matches!(app.state.data, Data::Failed(_)));
        assert_eq!(app.screen(), Screen::Decrypt);
    }

    fn wait_one(worker: &mut Worker) -> skyward_ui::app::RootReport {
        let mut pollfd = libc::pollfd {
            fd: worker.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut pollfd, 1, 3000) }, 1);
        assert!(worker.busy());
        let mut reports = worker.take();
        assert_eq!(reports.len(), 1);
        assert!(!worker.busy());
        reports.remove(0)
    }

    fn task(sequence: u64, operation: RootOperation) -> RootTask {
        RootTask {
            id: RootRequestId {
                epoch: 71,
                sequence,
            },
            operation,
        }
    }

    #[test]
    fn actual_probe_rechecks_mountinfo_before_every_task_and_maps_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        let mountinfo = dir.path().join("mountinfo");
        let mut worker = Worker::start(
            RootModules::at(dir.path().join("missing")),
            SystemAccess::from_mountinfo(&mountinfo),
        )
        .unwrap();
        let states = [
            (
                "24 1 0:1 / / rw - rootfs rootfs rw\n25 24 8:1 / /data rw - ext4 /dev/data rw\n",
                RootUnavailable::DirectoryMissing,
            ),
            (
                "24 1 0:1 / / rw - rootfs rootfs rw\n",
                RootUnavailable::DataUnmounted,
            ),
            ("", RootUnavailable::MountUnknown),
        ];
        for (index, (contents, expected)) in states.into_iter().enumerate() {
            fs::write(&mountinfo, contents).unwrap();
            let task = task(index as u64, RootOperation::Scan);
            worker.submit(task.clone()).unwrap();
            let report = wait_one(&mut worker);
            assert_eq!(report.task, task);
            assert_eq!(report.result, Err(RootFailure::Unavailable(expected)));
        }
        fs::remove_file(&mountinfo).unwrap();
        worker.submit(task(4, RootOperation::Scan)).unwrap();
        let report = wait_one(&mut worker);
        assert!(matches!(report.access, RootAccess::Unknown(_)));
        assert_eq!(
            report.result,
            Err(RootFailure::Unavailable(RootUnavailable::MountUnknown))
        );
    }

    #[test]
    fn de_modules_work_with_ce_locked_and_readonly_blocks_only_writes() {
        use skyward_root_modules::ErrorKind;
        use skyward_ui::app::RootOutcome;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("modules");
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::write(root.join("alpha/module.prop"), "id=alpha\nname=Alpha\n").unwrap();
        let mountinfo = dir.path().join("mountinfo");
        let mounted = |mode| {
            format!(
                "24 1 0:1 / / rw - rootfs rootfs rw\n25 24 8:1 / /data {mode} - ext4 /dev/data rw\n"
            )
        };
        fs::write(&mountinfo, mounted("ro")).unwrap();
        let mut worker = Worker::start(
            RootModules::at(&root),
            SystemAccess::from_mountinfo(&mountinfo),
        )
        .unwrap();
        worker.submit(task(1, RootOperation::Scan)).unwrap();
        let report = wait_one(&mut worker);
        assert_eq!(
            report.access,
            RootAccess::Mounted {
                read_only: true,
                ce_unlocked: false
            }
        );
        let RootOutcome::Scanned(snapshot) = report.result.unwrap() else {
            panic!("scan readback")
        };
        assert_eq!(snapshot.modules.len(), 1);
        let key = snapshot.modules[0].key.clone();
        worker
            .submit(task(
                2,
                RootOperation::SetEnabled {
                    key: key.clone(),
                    enabled: false,
                },
            ))
            .unwrap();
        assert!(
            matches!(wait_one(&mut worker).result, Err(RootFailure::Backend(error)) if error.kind == ErrorKind::ReadOnly && !error.may_have_changed)
        );
        assert!(!root.join("alpha/disable").exists());
        fs::write(&mountinfo, mounted("rw")).unwrap();
        worker
            .submit(task(
                3,
                RootOperation::SetEnabled {
                    key,
                    enabled: false,
                },
            ))
            .unwrap();
        let report = wait_one(&mut worker);
        assert_eq!(
            report.access,
            RootAccess::Mounted {
                read_only: false,
                ce_unlocked: false
            }
        );
        let RootOutcome::Changed(changed) = report.result.unwrap() else {
            panic!("write readback")
        };
        assert!(!changed.flags.enabled);
        assert!(root.join("alpha/disable").is_file());
        assert_eq!(
            fs::read_to_string(root.join("alpha/module.prop")).unwrap(),
            "id=alpha\nname=Alpha\n"
        );
    }

    #[test]
    fn conflict_feedback_completes_storage_jobs_and_keeps_navigation_available() {
        use skyward_ui::app::{
            App, BackupEnd, Data, Effect, EraseStop, FileOp, FsAction, Install, PartStop, Place, Screen,
            Target,
        };
        let mut app = App::new(Screen::Home, 400, 800, 1.0);
        app.state.data = Data::Open;
        assert!(super::block_effect(
            &mut app,
            &Effect::InstallPath("/fixture.zip".into()),
            10
        ));
        assert!(matches!(
            app.state.install,
            Install::Finished {
                outcome: skyward_install::Outcome::Failed(_),
                ..
            }
        ));
        assert!(super::block_effect(&mut app, &Effect::FactoryReset, 20));
        assert!(matches!(
            app.state.erase.outcome,
            Some(Err(EraseStop::Closed(_)))
        ));
        assert_eq!(app.state.data, Data::Open);
        assert!(super::block_effect(
            &mut app,
            &Effect::Filesystem {
                name: "userdata".into(),
                action: FsAction::Repair
            },
            30
        ));
        assert!(matches!(
            app.state.part_work.as_ref().unwrap().outcome,
            Some(Err(PartStop::Failed(_)))
        ));
        assert!(super::block_effect(
            &mut app,
            &Effect::Backup {
                parts: [true; 5],
                place: Place::Storage,
                compress: false,
                verify: true
            },
            40
        ));
        assert!(matches!(
            app.state.backup_job.as_ref().unwrap().outcome,
            Some(BackupEnd::Failed(_))
        ));
        for effect in [
            Effect::Mount("system".into()),
            Effect::Unmount("system".into()),
        ] {
            assert!(super::block_effect(&mut app, &effect, 50));
            assert_eq!(
                app.state.mount_failure.as_ref().unwrap().mounting,
                matches!(effect, Effect::Mount(_))
            );
        }
        for effect in [
            Effect::PasteMany {
                op: FileOp::Copy,
                paths: vec!["/fixture/a".into(), "/fixture/b".into()],
                into: "/fixture/out".into(),
                clash: None,
            },
            Effect::DeleteMany(vec!["/fixture/a".into(), "/fixture/b".into()]),
        ] {
            assert!(super::block_effect(&mut app, &effect, 55), "file batches wait for root-module work");
            assert!(app.state.job.is_none(), "blocked effects never claim a file job");
            assert_eq!(app.state.data, Data::Open);
        }
        let before = app.screen();
        assert!(super::block_effect(
            &mut app,
            &Effect::Reboot(Target::System),
            60
        ));
        assert_eq!(app.screen(), before);
        assert!(app.deadline(60).is_some(), "a visible report expires later");
        assert!(!super::block_effect(&mut app, &Effect::Haptic, 60));
        assert!(!super::block_effect(
            &mut app,
            &Effect::ReadDir("/fixture".into()),
            60
        ));
        assert_eq!(app.state.data, Data::Open);
    }

    #[test]
    fn actual_probe_distinguishes_mount_layers_readonly_options_and_invalid_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let mountinfo = dir.path().join("mountinfo");
        let mut probe = SystemAccess::from_mountinfo(&mountinfo);
        let root = "24 1 0:1 / / rw - rootfs rootfs rw\n";
        let states = [
            ("25 24 8:1 / /data rw - ext4 /dev/data rw\n", Some(false)),
            ("25 24 8:1 / /data rw - ext4 /dev/data ro\n", Some(true)),
            (
                "25 24 8:1 / /data ro - ext4 /dev/data rw\n26 25 8:2 / /data/adb rw - ext4 /dev/adb rw\n",
                Some(false),
            ),
            (
                "25 24 8:1 / /data rw - ext4 /dev/data rw\n26 25 8:1 / /data/adb/modules ro - ext4 /dev/data rw\n",
                Some(true),
            ),
            (
                "25 24 8:1 / /data rw - ext4 /dev/data rw\n26 25 8:2 / /data/adb rw - ext4 /dev/adb rw\n27 24 8:3 / /data ro - ext4 /dev/new rw\n",
                Some(true),
            ),
            ("25 24 8:1 / /data-shadow rw - ext4 /dev/data rw\n", None),
            (
                "25 24 8:1 / /data/adb/modules rw - ext4 /dev/data rw\n",
                None,
            ),
        ];
        for (contents, expected) in states {
            fs::write(&mountinfo, format!("{root}{contents}")).unwrap();
            let expected =
                expected.map_or(RootAccess::Unmounted, |read_only| RootAccess::Mounted {
                    read_only,
                    ce_unlocked: false,
                });
            assert_eq!(probe.check(), expected, "{contents}");
        }
        for invalid in [
            "",
            "25 24 8:x / /data rw - ext4 /dev/data rw",
            "25 24 8:1 / data rw - ext4 /dev/data rw",
            "25 24 8:1 / /data ro,rw - ext4 /dev/data rw",
            "25 24 8:1 / /data rw ext4 /dev/data rw",
        ] {
            fs::write(&mountinfo, invalid).unwrap();
            assert!(matches!(probe.check(), RootAccess::Unknown(_)), "{invalid}");
        }
    }

    #[test]
    fn an_accepted_write_survives_back_and_the_next_visit_scans_after_it() {
        use skyward_info::{Boot, Cpu, DeviceInfo, Storage};
        use skyward_ui::Fonts;
        use skyward_ui::app::{Action, App, Effect, Key, RootOutcome, RootRow, Screen, Touch};
        let fonts_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts");
        let fonts = Fonts::load(
            format!("{fonts_dir}/MiSansVF.ttf"),
            0,
            format!("{fonts_dir}/KirkMono-Regular.ttf"),
            format!("{fonts_dir}/LexendDeca-VariableFont_wght.ttf"),
        )
        .unwrap();
        let info = DeviceInfo {
            model: "Runtime fixture".into(),
            codename: "runtime-fixture".into(),
            soc: None,
            cpu: Cpu {
                cores: 1,
                max_khz: None,
            },
            ram_kib: 1_048_576,
            panel: Some((400, 2400)),
            screen: None,
            os_version: None,
            android: None,
            locale: None,
            time_zone: None,
            security_patch: None,
            kernel: "HOST FIXTURE".into(),
            storage: Storage {
                total: 1_000_000_000,
                free: None,
            },
            battery: None,
            slot: None,
            snapshot: skyward_vab::SnapshotState::None,
            boot: Boot {
                unlocked: None,
                verified: None,
            },
        };
        let tap = |app: &mut App, action: Action, now| {
            let rect = app
                .frame(&fonts, &info)
                .hits
                .iter()
                .find(|hit| hit.action == action)
                .expect("real page control")
                .rect;
            let (x, y) = rect.centre();
            assert!(y > 0.0 && y < 2400.0);
            let mut fx = app.touch(Touch::Down(x, y), &fonts, now);
            fx.extend(app.touch(Touch::Up, &fonts, now + 20));
            let mut tasks = fx.into_iter().filter_map(|fx| match fx {
                Effect::RootModules(task) => Some(task),
                Effect::Haptic => None,
                other => panic!("unexpected effect {other:?}"),
            });
            let task = tasks.next().expect("one real Root request");
            assert!(tasks.next().is_none());
            task
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("modules");
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::write(root.join("alpha/module.prop"), "id=alpha\nname=Alpha\n").unwrap();
        let mountinfo = dir.path().join("mountinfo");
        fs::write(&mountinfo, "24 1 8:1 / /data rw - ext4 /dev/data rw\n").unwrap();
        let mut worker = Worker::start(
            RootModules::at(&root),
            SystemAccess::from_mountinfo(&mountinfo),
        )
        .unwrap();
        let mut app = App::new(Screen::Home, 400, 2400, 1.0);
        let first = tap(&mut app, Action::Open(Screen::RootModules), 10);
        worker.submit(first.clone()).unwrap();
        app.report_root_modules(wait_one(&mut worker), 40);
        let change = tap(
            &mut app,
            Action::RootModuleEnabled {
                row: RootRow {
                    snapshot: first.id,
                    index: 0,
                },
                enabled: false,
            },
            100,
        );
        worker.submit(change.clone()).unwrap();
        assert!(app.key(Key::Back, 200).is_empty());
        assert_eq!(app.screen(), Screen::Home);
        let scan = tap(&mut app, Action::Open(Screen::RootModules), 300);
        assert!(scan.id.epoch > change.id.epoch);
        worker.submit(scan.clone()).unwrap();
        let mut reports = Vec::new();
        while reports.len() < 2 {
            let mut pollfd = libc::pollfd {
                fd: worker.fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut pollfd, 1, 3000) }, 1);
            reports.extend(worker.take());
        }
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].task, change);
        assert!(matches!(reports[0].result, Ok(RootOutcome::Changed(_))));
        assert_eq!(reports[1].task, scan);
        let waiting = app.state.root_modules.clone();
        app.report_root_modules(reports.remove(0), 400);
        assert_eq!(
            app.state.root_modules, waiting,
            "old visit cannot overwrite this scan"
        );
        app.report_root_modules(reports.remove(0), 401);
        assert!(
            !app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
                .flags
                .enabled
        );
        assert!(root.join("alpha/disable").exists());
        assert!(!worker.busy());
    }

    #[test]
    fn malformed_mount_evidence_never_claims_data_is_mounted() {
        let dir = tempfile::tempdir().unwrap();
        let mountinfo = dir.path().join("mountinfo");
        fs::write(&mountinfo, "x y z / /data rw - ext4 /dev/data rw\n").unwrap();
        let mut probe = SystemAccess::from_mountinfo(mountinfo);
        assert!(matches!(probe.check(), RootAccess::Unknown(_)));
    }

    #[test]
    fn rootfs_only_reports_unmounted_and_stays_busy_until_taken() {
        let dir = tempfile::tempdir().unwrap();
        let mountinfo = dir.path().join("mountinfo");
        fs::write(&mountinfo, "24 1 0:1 / / rw,relatime - rootfs rootfs rw\n").unwrap();

        let task = RootTask {
            id: RootRequestId {
                epoch: 4,
                sequence: 7,
            },
            operation: RootOperation::Scan,
        };
        let mut worker = Worker::start(
            RootModules::at(dir.path().join("modules")),
            SystemAccess::from_mountinfo(&mountinfo),
        )
        .unwrap();

        worker.submit(task.clone()).unwrap();
        assert!(worker.busy());

        let mut pollfd = libc::pollfd {
            fd: worker.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut pollfd, 1, 3000) }, 1);
        assert!(worker.busy());

        let reports = worker.take();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].task, task);
        assert_eq!(reports[0].access, RootAccess::Unmounted);
        assert!(matches!(
            reports[0].result,
            Err(RootFailure::Unavailable(RootUnavailable::DataUnmounted))
        ));
        assert!(!worker.busy());
        assert!(worker.take().is_empty());
    }
}
