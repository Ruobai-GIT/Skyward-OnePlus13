//! RUNTIME-001 regression at the approved production Worker -> RootReport -> App seam.
//! Kernel restrictions affect only a disposable child's real Worker thread.
#![cfg(target_os = "linux")]

#[path = "../src/root_modules.rs"]
mod root_modules;

use root_modules::{AccessProbe, SystemAccess, Worker};
use skyward_info::{Boot, Cpu, DeviceInfo, Storage};
use skyward_root_modules::{Error, ErrorKind, RootModules};
use skyward_ui::app::{
    Action, App, Confirm, Effect, RootAccess, RootFailure, RootOperation, RootReport, RootRow,
    RootTask, RootUnavailable, RootView, Screen, Touch,
};
use skyward_ui::{Canvas, Fonts, lang::Lang, widgets};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const W: u32 = 600;
const H: u32 = 2400;
const WARNING: &str = "The result is unconfirmed. Refresh to check the on-disk state";
const CHILD: &str = "SKYWARD_RUNTIME_REPAIR_CHILD";
const FIXTURE: &str = "SKYWARD_RUNTIME_REPAIR_FIXTURE";

#[derive(Clone, Copy)]
struct Fault {
    syscall: libc::c_long,
    create_only: bool,
    errno: i32,
}

impl Fault {
    fn install(self) {
        let instruction = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
        let mut filter = vec![
            instruction(0x20, 0, 0, 0), // seccomp_data.nr
            instruction(0x15, 0, if self.create_only { 3 } else { 1 }, self.syscall as u32),
        ];
        if self.create_only {
            filter.push(instruction(0x20, 0, 0, 32)); // openat args[2]: flags
            filter.push(instruction(0x45, 0, 1, libc::O_CREAT as u32));
        }
        filter.push(instruction(0x06, 0, 0, 0x0005_0000 | self.errno as u32));
        filter.push(instruction(0x06, 0, 0, 0x7fff_0000));
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: initialized BPF storage outlives prctl. Without TSYNC these
        // restrictions apply only to this disposable child's Worker thread.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, 2, &program), 0);
        }
    }
}

struct FaultProbe {
    access: SystemAccess,
    fault: Fault,
    calls: usize,
}

impl AccessProbe for FaultProbe {
    fn check(&mut self) -> RootAccess {
        let access = self.access.check();
        self.calls += 1;
        if self.calls == 2 {
            self.fault.install();
        }
        access
    }
}

fn child(test: &str, case: &str) -> bool {
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD, case)
        .env(FIXTURE, directory.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("case={case} status={}\n{stdout}{stderr}", output.status);
    assert!(stdout.contains("kernel_errno="), "child must reach the real kernel fault");
    output.status.success()
}

fn fonts() -> Fonts {
    let base = concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts");
    Fonts::load(
        format!("{base}/MiSansVF.ttf"),
        0,
        format!("{base}/KirkMono-Regular.ttf"),
        format!("{base}/LexendDeca-VariableFont_wght.ttf"),
    )
    .unwrap()
}

fn info() -> DeviceInfo {
    DeviceInfo {
        model: "RUNTIME-001 HOST FIXTURE".into(),
        codename: "runtime-repair-fixture".into(),
        soc: None,
        cpu: Cpu { cores: 1, max_khz: None },
        ram_kib: 1_048_576,
        panel: Some((W, H)),
        screen: None,
        os_version: None,
        android: None,
        locale: None,
        time_zone: None,
        security_patch: None,
        kernel: "HOST ONLY".into(),
        storage: Storage { total: 1_000_000_000, free: None },
        battery: None,
        slot: None,
        snapshot: skyward_vab::SnapshotState::None,
        boot: Boot { unlocked: None, verified: None },
    }
}

fn root_task(effects: Vec<Effect>) -> RootTask {
    let mut tasks = effects.into_iter().filter_map(|effect| match effect {
        Effect::RootModules(task) => Some(task),
        Effect::Haptic => None,
        other => panic!("unexpected effect {other:?}"),
    });
    let task = tasks.next().expect("one real Root task");
    assert!(tasks.next().is_none(), "one submission per action");
    task
}

fn tap(app: &mut App, fonts: &Fonts, info: &DeviceInfo, action: Action, now: u64) -> Vec<Effect> {
    let rect = app.frame(fonts, info).hits.iter()
        .find(|hit| hit.action == action).expect("real rendered control").rect;
    let (x, y) = rect.centre();
    assert!(y > 0.0 && y < H as f32 - 24.0, "control must be visible: {y}");
    let mut effects = app.touch(Touch::Down(x, y), fonts, now);
    effects.extend(app.touch(Touch::Up, fonts, now + 20));
    effects
}

fn removal(app: &mut App, fonts: &Fonts, info: &DeviceInfo, row: RootRow) -> RootTask {
    let effects = tap(app, fonts, info, Action::RootModuleRemove(row), 100);
    assert!(effects.iter().all(|effect| matches!(effect, Effect::Haptic)));
    let rect = app.frame(fonts, info).hits.iter()
        .find(|hit| hit.action == Action::Confirm(Confirm::RootModuleRemove))
        .expect("rendered removal confirmation").rect;
    let y = rect.y + rect.h / 2.0;
    assert!(y < H as f32 - 24.0, "confirmation must be visible");
    let start = rect.x + app.theme().m.knob / 2.0;
    let end = rect.x + rect.w - app.theme().m.knob / 2.0;
    let mut effects = app.touch(Touch::Down(start, y), fonts, 200);
    effects.extend(app.touch(Touch::Move(end, y), fonts, 240));
    effects.extend(app.touch(Touch::Up, fonts, 280));
    root_task(effects)
}

fn report(worker: &mut Worker) -> RootReport {
    let mut poll = libc::pollfd { fd: worker.fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: poll points to one initialized, live descriptor record.
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1, "real Worker wakeup");
    assert_ne!(poll.revents & libc::POLLIN, 0);
    assert!(worker.busy());
    let mut reports = worker.take();
    assert_eq!(reports.len(), 1);
    assert!(!worker.busy());
    reports.remove(0)
}

fn fixture(base: &Path, fault: Fault) -> (PathBuf, Worker) {
    let root = base.join("modules");
    fs::create_dir_all(root.join("alpha")).unwrap();
    fs::write(root.join("alpha/module.prop"), b"id=alpha\nname=Alpha\n").unwrap();
    fs::write(root.join("alpha/sentinel"), b"unchanged module payload\0\xff").unwrap();
    let mountinfo = base.join("mountinfo");
    fs::write(&mountinfo, b"24 1 8:1 / /data rw - ext4 /dev/data rw\n").unwrap();
    let worker = Worker::start(
        RootModules::at(&root),
        FaultProbe { access: SystemAccess::from_mountinfo(mountinfo), fault, calls: 0 },
    ).unwrap();
    (root, worker)
}

/// Match the contract's literal warning in actual production raster output.
/// Public paragraph drawing supplies glyphs, not a duplicate page renderer;
/// four references account for the renderer's quarter-pixel glyph positions.
fn warning_is_rendered(app: &mut App, fonts: &Fonts, info: &DeviceInfo) -> bool {
    let theme = app.theme();
    let actual = app.whole_frame(fonts, info).canvas.data.clone();
    let stride = W as usize * 4;
    let bg = [theme.pal.bg.r, theme.pal.bg.g, theme.pal.bg.b, theme.pal.bg.a];
    (0..4).any(|quarter| {
        let mut expected = Canvas::filled(W, 160, theme.pal.bg);
        widgets::paragraph(&mut expected, &theme, fonts, quarter as f32 / 4.0, WARNING);
        let ink: Vec<_> = expected.data.chunks_exact(stride).enumerate()
            .filter(|(_, row)| row.as_chunks::<4>().0.iter().any(|pixel| *pixel != bg))
            .map(|(index, _)| index).collect();
        let first = *ink.first().expect("literal warning has visible ink");
        let last = *ink.last().unwrap();
        let expected = &expected.data[first * stride..(last + 1) * stride];
        actual.windows(expected.len()).step_by(stride).any(|rows| rows == expected)
    })
}

#[test]
fn after_write_errno_preserves_uncertainty_through_worker_report_and_app_refresh() {
    let Ok(case) = std::env::var(CHILD) else {
        let mut results = Vec::new();
        for operation in ["disable", "remove"] {
            for syscall in ["fchmod", "fsync"] {
                for errno in ["eperm", "eacces", "enokey"] {
                    let case = format!("{operation}-{syscall}-{errno}");
                    results.push(child("after_write_errno_preserves_uncertainty_through_worker_report_and_app_refresh", &case));
                }
            }
        }
        assert!(results.iter().all(|passed| *passed), "all real after-write cases must pass");
        return;
    };
    let parts: Vec<_> = case.split('-').collect();
    let remove = parts[0] == "remove";
    let (syscall, context) = match parts[1] {
        "fchmod" => (libc::SYS_fchmod, "set new marker mode"),
        "fsync" => (libc::SYS_fsync, "sync new marker"),
        _ => panic!("unknown syscall case"),
    };
    let (errno, kind) = match parts[2] {
        "eperm" => (libc::EPERM, ErrorKind::PermissionDenied),
        "eacces" => (libc::EACCES, ErrorKind::PermissionDenied),
        "enokey" => (libc::ENOKEY, ErrorKind::KeyUnavailable),
        _ => panic!("unknown errno case"),
    };
    let base = PathBuf::from(std::env::var_os(FIXTURE).unwrap());
    let (root, mut worker) = fixture(&base, Fault { syscall, create_only: false, errno });
    let (fonts, info) = (fonts(), info());
    let mut app = App::new(Screen::RootModules, W, H, 1.0);
    app.state.lang = Lang::En;
    let scan = root_task(app.arrive());
    worker.submit(scan.clone()).unwrap();
    app.report_root_modules(report(&mut worker), 10);
    assert_eq!(app.state.root_modules.view, RootView::Ready);
    let confirmed = app.state.root_modules.snapshot.clone();
    let row = RootRow { snapshot: scan.id, index: 0 };
    let change = if remove {
        removal(&mut app, &fonts, &info, row)
    } else {
        root_task(tap(&mut app, &fonts, &info, Action::RootModuleEnabled { row, enabled: false }, 100))
    };
    assert_eq!(app.state.root_modules.snapshot, confirmed, "pending is not optimistic");
    worker.submit(change.clone()).unwrap();
    let failed = report(&mut worker);
    let marker = root.join("alpha").join(if remove { "remove" } else { "disable" });
    assert!(marker.is_file(), "marker is actually created before the failure");
    assert_eq!(fs::read(&marker).unwrap(), b"");
    assert_eq!(fs::read(root.join("alpha/module.prop")).unwrap(), b"id=alpha\nname=Alpha\n");
    assert_eq!(fs::read(root.join("alpha/sentinel")).unwrap(), b"unchanged module payload\0\xff");
    println!("kernel_errno={errno} syscall={} disk_marker=true report={failed:?}", parts[1]);
    assert_eq!(failed.task, change);
    assert_eq!(failed.access, RootAccess::Mounted { read_only: false, ce_unlocked: false });
    let expected = RootFailure::Backend(Error {
        kind, context: context.into(), raw_os_error: Some(errno), may_have_changed: true,
    });
    assert_eq!(failed.result, Err(expected.clone()), "runtime must retain the complete after-write error");
    app.report_root_modules(failed, 400);
    assert_eq!(app.state.root_modules.view, RootView::Failed(expected));
    assert_eq!(app.state.root_modules.snapshot, confirmed, "retain last confirmed cards");
    assert_eq!(app.state.root_modules.snapshot_id, Some(scan.id));
    assert!(app.state.root_modules.pending.is_none());
    assert!(warning_is_rendered(&mut app, &fonts, &info), "real page must render the literal uncertain-disk warning");
    assert!(!app.frame(&fonts, &info).hits.iter().any(|hit| matches!(hit.action,
        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_) | Action::Confirm(Confirm::RootModuleRemove)
    )), "failed cards stay disabled until refresh");
    let refresh = root_task(tap(&mut app, &fonts, &info, Action::RefreshRootModules, 500));
    assert_eq!(refresh.operation, RootOperation::Scan);
    assert_eq!(app.state.root_modules.snapshot, confirmed);
    worker.submit(refresh.clone()).unwrap();
    app.report_root_modules(report(&mut worker), 600);
    assert_eq!(app.state.root_modules.view, RootView::Ready);
    assert_eq!(app.state.root_modules.snapshot_id, Some(refresh.id));
    let flags = app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags;
    assert_eq!(flags.enabled, remove);
    assert_eq!(flags.pending_remove, remove);
    assert!(!warning_is_rendered(&mut app, &fonts, &info), "successful rescan clears the uncertainty warning");
    let has_mutable_hits = app.frame(&fonts, &info).hits.iter().any(|hit| matches!(hit.action,
        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_)
    ));
    assert_eq!(has_mutable_hits, !remove, "pending removal correctly remains view-only");
    println!("worker_report_fields=preserved app_snapshot=retained uncertain_warning=rendered refresh=ready flags={flags:?}");
}

#[test]
fn before_write_errors_keep_unavailable_classification_and_no_marker() {
    let Ok(case) = std::env::var(CHILD) else {
        let mut results = Vec::new();
        for operation in ["disable", "remove"] {
            for errno in ["eperm", "eacces", "enokey"] {
                let case = format!("{operation}-create-{errno}");
                results.push(child("before_write_errors_keep_unavailable_classification_and_no_marker", &case));
            }
        }
        assert!(results.iter().all(|passed| *passed), "pre-write classification must be preserved");
        return;
    };
    let parts: Vec<_> = case.split('-').collect();
    let remove = parts[0] == "remove";
    let (errno, unavailable) = match parts[2] {
        "eperm" => (libc::EPERM, RootUnavailable::PermissionDenied),
        "eacces" => (libc::EACCES, RootUnavailable::PermissionDenied),
        "enokey" => (libc::ENOKEY, RootUnavailable::KeyUnavailable),
        _ => panic!("unknown errno case"),
    };
    let base = PathBuf::from(std::env::var_os(FIXTURE).unwrap());
    let (root, mut worker) = fixture(&base, Fault {
        syscall: libc::SYS_openat, create_only: true, errno,
    });
    let (fonts, info) = (fonts(), info());
    let mut app = App::new(Screen::RootModules, W, H, 1.0);
    app.state.lang = Lang::En;
    let scan = root_task(app.arrive());
    worker.submit(scan.clone()).unwrap();
    app.report_root_modules(report(&mut worker), 10);
    assert_eq!(app.state.root_modules.view, RootView::Ready);
    let confirmed = app.state.root_modules.snapshot.clone();
    let row = RootRow { snapshot: scan.id, index: 0 };
    let change = if remove {
        removal(&mut app, &fonts, &info, row)
    } else {
        root_task(tap(&mut app, &fonts, &info, Action::RootModuleEnabled { row, enabled: false }, 100))
    };
    worker.submit(change.clone()).unwrap();
    let failed = report(&mut worker);
    assert!(!root.join("alpha/disable").exists());
    assert!(!root.join("alpha/remove").exists());
    assert_eq!(fs::read(root.join("alpha/module.prop")).unwrap(), b"id=alpha\nname=Alpha\n");
    assert_eq!(fs::read(root.join("alpha/sentinel")).unwrap(), b"unchanged module payload\0\xff");
    println!("kernel_errno={errno} syscall=openat-O_CREAT disk_marker=false report={failed:?}");
    assert_eq!(failed.task, change);
    assert_eq!(failed.result, Err(RootFailure::Unavailable(unavailable.clone())));
    app.report_root_modules(failed, 400);
    assert_eq!(app.state.root_modules.view, RootView::Unavailable(unavailable));
    assert_eq!(app.state.root_modules.snapshot, confirmed);
    assert_eq!(app.state.root_modules.snapshot_id, Some(scan.id));
    assert!(!warning_is_rendered(&mut app, &fonts, &info));
    let refresh = root_task(tap(&mut app, &fonts, &info, Action::RefreshRootModules, 500));
    worker.submit(refresh).unwrap();
    app.report_root_modules(report(&mut worker), 600);
    assert_eq!(app.state.root_modules.view, RootView::Ready);
    assert_eq!(app.state.root_modules.snapshot, confirmed);
    assert!(app.frame(&fonts, &info).hits.iter().any(|hit| matches!(hit.action,
        Action::RootModuleEnabled { .. }
    )));
    println!("pre_write_unavailable=preserved disk_unchanged=true refresh=ready");
}

#[test]
fn missing_root_scan_still_reaches_app_as_directory_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let mountinfo = directory.path().join("mountinfo");
    fs::write(&mountinfo, b"24 1 8:1 / /data rw - ext4 /dev/data rw\n").unwrap();
    let absent = directory.path().join("absent");
    let mut worker = Worker::start(
        RootModules::at(&absent), SystemAccess::from_mountinfo(mountinfo),
    ).unwrap();
    let mut app = App::new(Screen::RootModules, W, H, 1.0);
    let scan = root_task(app.arrive());
    worker.submit(scan.clone()).unwrap();
    let failed = report(&mut worker);
    assert_eq!(failed.task, scan);
    assert_eq!(failed.result, Err(RootFailure::Unavailable(RootUnavailable::DirectoryMissing)));
    app.report_root_modules(failed, 10);
    assert_eq!(app.state.root_modules.view, RootView::Unavailable(RootUnavailable::DirectoryMissing));
    assert!(app.state.root_modules.snapshot.is_none());
    assert!(!absent.exists());
}
