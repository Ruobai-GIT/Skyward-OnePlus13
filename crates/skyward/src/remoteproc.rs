//! Start configured processors by stable identity after their firmware is
//! mounted. Kernel sysfs operations belong to detached, single-flight tasks;
//! a slow driver must not hold the recovery's startup or readings thread.

use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

const NAME: &CStr = c"name";
const STATE: &CStr = c"state";

fn opened(fd: i32) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // openat returns a fresh descriptor owned exactly once by this File.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn read_relative(directory: &File, leaf: &CStr) -> io::Result<String> {
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    let mut file = opened(fd)?;
    let mut value = String::new();
    file.read_to_string(&mut value)?;
    Ok(value)
}

fn open_relative(directory: &File, leaf: &CStr, flags: i32) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            leaf.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    opened(fd)
}

fn pin_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Started {
    Requested(PathBuf),
    Running(PathBuf),
}

struct Processor {
    node: PathBuf,
    directory: File,
}

impl Processor {
    fn confirm(&self, name: &str) -> Result<()> {
        ensure!(
            read_relative(&self.directory, NAME)?.trim() == name,
            "remote processor identity changed before starting {name}"
        );
        Ok(())
    }
}

/// Only an exact, unique `name` may choose a processor. No enumeration
/// number or fallback target is accepted. Unknown states are left alone.
pub(crate) fn start_at(root: &Path, name: &str) -> Result<Started> {
    start_selected(select_at(root, name)?, name)
}

fn select_at(root: &Path, name: &str) -> Result<Processor> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "invalid remote processor name: {name:?}"
    );
    let mut found = None;
    for entry in
        fs::read_dir(root).with_context(|| format!("enumerate processors at {}", root.display()))?
    {
        let entry = entry.context("read remote processor entry")?;
        let file = entry.file_name();
        let Some(index) = file
            .to_str()
            .and_then(|file| file.strip_prefix("remoteproc"))
        else {
            continue;
        };
        if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // Sysfs class entries are links. Resolve once, then pin the directory
        // before reading its name; later class/path reuse cannot retarget IO.
        let node = fs::canonicalize(entry.path()).with_context(|| {
            format!(
                "resolve remote processor entry at {}",
                entry.path().display()
            )
        })?;
        let directory = pin_directory(&node)
            .with_context(|| format!("pin remote processor directory at {}", node.display()))?;
        let actual = read_relative(&directory, NAME)
            .with_context(|| format!("read remote processor name at {}", node.display()))?;
        if actual.trim() == name {
            ensure!(
                found.is_none(),
                "more than one remote processor is named {name}"
            );
            found = Some(Processor { node, directory });
        }
    }
    found.with_context(|| format!("no remote processor named {name}"))
}

fn start_selected(processor: Processor, name: &str) -> Result<Started> {
    processor.confirm(name)?;
    let state = read_relative(&processor.directory, STATE)
        .with_context(|| format!("read state of {name} at {}", processor.node.display()))?;
    processor.confirm(name)?;
    match state.trim() {
        "running" | "start" => return Ok(Started::Running(processor.node)),
        "offline" => {}
        state => anyhow::bail!("{name} is {state:?}; leaving its state unchanged"),
    }
    // Both the directory and the opened state file remain pinned. Never
    // create an attribute, and never follow a substituted attribute link.
    let result = open_relative(&processor.directory, STATE, libc::O_WRONLY);
    let result = match result {
        Ok(mut file) => {
            processor.confirm(name)?;
            file.write_all(b"start")
        }
        Err(error) => Err(error),
    };
    finish_start(processor, name, result)
}

fn finish_start(processor: Processor, name: &str, result: io::Result<()>) -> Result<Started> {
    if let Err(error) = result {
        // A boot/kernel task may have won the start race. Only this same
        // pinned, still-named processor being active permits success.
        processor.confirm(name)?;
        let active = read_relative(&processor.directory, STATE)
            .is_ok_and(|value| matches!(value.trim(), "running" | "start"));
        processor.confirm(name)?;
        if active {
            return Ok(Started::Running(processor.node));
        }
        return Err(error).with_context(|| format!("start {name} at {}", processor.node.display()));
    }
    Ok(Started::Requested(processor.node))
}

static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Flight(String);

impl Drop for Flight {
    fn drop(&mut self) {
        // This lock is held only for bookkeeping, never for filesystem IO.
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.0);
    }
}

/// The handle's normal Drop detaches. In particular this does not use the
/// generic Worker, whose Drop joins and could reintroduce a startup wait.
fn spawn_once(
    name: String,
    work: impl FnOnce() + Send + 'static,
) -> Result<Option<JoinHandle<()>>> {
    {
        let mut active = IN_FLIGHT.lock().unwrap_or_else(|error| error.into_inner());
        if !active.insert(name.clone()) {
            return Ok(None);
        }
    }
    let flight = Flight(name);
    let handle = thread::Builder::new()
        .name("firmware-start".into())
        .spawn(move || {
            let _flight = flight;
            work();
        })
        .context("start the firmware processor thread")?;
    Ok(Some(handle))
}

/// Called only after successful firmware mount/bind, including the already
/// mounted path. One request per processor; no stop/reset or polling loop.
/// There is no userspace deadline that can cancel a blocked sysfs write.
/// Scheduling failures are logged; optional processors do not stop recovery.
#[cfg(target_os = "android")]
pub(crate) fn after_mount(names: &[String]) {
    for name in names {
        let worker_name = name.clone();
        let task = spawn_once(name.clone(), move || {
            let name = worker_name;
            let at = std::time::Instant::now();
            let _ = skyward_sys::kmsg(&format!("Firmware processor: phase=begin name={name}"));
            match start_at(Path::new("/sys/class/remoteproc"), &name) {
                Ok(started) => {
                    let (result, node) = match started {
                        Started::Requested(node) => ("requested", node),
                        Started::Running(node) => ("already_running", node),
                    };
                    // Do not reopen a class/path after dropping its pinned
                    // directory just to report state from a possible new node.
                    let state = if result == "requested" {
                        "start_requested"
                    } else {
                        "active_observed"
                    };
                    let _ = skyward_sys::kmsg(&format!(
                        "Firmware processor: phase=complete name={name} node={} result={result} state={state:?} elapsed_ms={}",
                        node.display(),
                        at.elapsed().as_millis()
                    ));
                }
                Err(error) => {
                    let _ = skyward_sys::kmsg(&format!(
                        "Firmware processor: phase=failed name={name} elapsed_ms={} error={error:#}",
                        at.elapsed().as_millis()
                    ));
                }
            }
        });
        match task {
            Ok(handle) => drop(handle),
            Err(error) => {
                let _ = skyward_sys::kmsg(&format!(
                    "Firmware processor: phase=dispatch_failed name={name} error={error:#}"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    const ADSP: &str = "3000000.remoteproc-adsp";
    const MSS: &str = "4080000.remoteproc-mss";

    fn processor(root: &Path, index: u32, name: &str, state: &str) -> PathBuf {
        let node = root.join(format!("remoteproc{index}"));
        fs::create_dir_all(&node).unwrap();
        fs::write(node.join("name"), format!("{name}\n")).unwrap();
        fs::write(node.join("state"), format!("{state}\n")).unwrap();
        node
    }

    #[test]
    fn first_boot_starts_named_adsp_and_leaves_mss_offline() {
        let root = tempfile::tempdir().unwrap();
        let adsp = processor(root.path(), 0, ADSP, "offline");
        let mss = processor(root.path(), 1, MSS, "offline");
        assert_eq!(
            start_at(root.path(), ADSP).unwrap(),
            Started::Requested(adsp.clone())
        );
        // A regular file records the bytes written; it does not implement
        // the sysfs command handler. Opening the attribute must not truncate.
        assert_eq!(fs::read_to_string(adsp.join("state")).unwrap(), "startne\n");
        assert_eq!(fs::read_to_string(mss.join("state")).unwrap(), "offline\n");
    }

    #[test]
    fn second_boot_running_adsp_is_left_running_and_mss_is_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let adsp = processor(root.path(), 1, ADSP, "running");
        let mss = processor(root.path(), 2, MSS, "offline");
        assert_eq!(
            start_at(root.path(), ADSP).unwrap(),
            Started::Running(adsp.clone())
        );
        assert_eq!(fs::read_to_string(adsp.join("state")).unwrap(), "running\n");
        assert_eq!(fs::read_to_string(mss.join("state")).unwrap(), "offline\n");
    }

    #[test]
    fn missing_ambiguous_or_crashed_processors_never_start_another_target() {
        let root = tempfile::tempdir().unwrap();
        let mss = processor(root.path(), 1, MSS, "offline");
        assert!(start_at(root.path(), ADSP).is_err());
        let first = processor(root.path(), 0, ADSP, "offline");
        let second = processor(root.path(), 2, ADSP, "crashed");
        assert!(start_at(root.path(), ADSP).is_err());
        assert_eq!(
            fs::read_to_string(first.join("state")).unwrap(),
            "offline\n"
        );
        assert_eq!(
            fs::read_to_string(second.join("state")).unwrap(),
            "crashed\n"
        );
        assert_eq!(fs::read_to_string(mss.join("state")).unwrap(), "offline\n");
        let only = tempfile::tempdir().unwrap();
        let node = processor(only.path(), 0, ADSP, "crashed");
        assert!(start_at(only.path(), ADSP).is_err());
        assert_eq!(fs::read_to_string(node.join("state")).unwrap(), "crashed\n");
    }

    #[test]
    fn sysfs_class_symlinks_are_matched_by_name() {
        let root = tempfile::tempdir().unwrap();
        let devices = tempfile::tempdir().unwrap();
        let adsp = processor(devices.path(), 9, ADSP, "offline");
        std::os::unix::fs::symlink(&adsp, root.path().join("remoteproc3")).unwrap();
        assert!(matches!(
            start_at(root.path(), ADSP).unwrap(),
            Started::Requested(_)
        ));
        // A regular file records the bytes written; it does not implement
        // the sysfs command handler. Opening the attribute must not truncate.
        assert_eq!(fs::read_to_string(adsp.join("state")).unwrap(), "startne\n");
    }

    #[test]
    fn rebinding_a_class_link_does_not_retarget_the_selected_processor() {
        let class = tempfile::tempdir().unwrap();
        let devices = tempfile::tempdir().unwrap();
        let adsp = processor(devices.path(), 0, ADSP, "offline");
        let mss = processor(devices.path(), 1, MSS, "offline");
        let link = class.path().join("remoteproc0");
        let replacement = class.path().join("replacement");
        std::os::unix::fs::symlink(&adsp, &link).unwrap();
        let selected = select_at(class.path(), ADSP).unwrap();
        std::os::unix::fs::symlink(&mss, &replacement).unwrap();
        assert!(link.starts_with(class.path()) && replacement.starts_with(class.path()));
        fs::rename(&replacement, &link).unwrap();
        assert!(matches!(
            start_selected(selected, ADSP).unwrap(),
            Started::Requested(_)
        ));
        assert_eq!(fs::read_to_string(adsp.join("state")).unwrap(), "startne\n");
        assert_eq!(fs::read_to_string(mss.join("state")).unwrap(), "offline\n");
    }

    #[test]
    fn reusing_a_device_path_does_not_retarget_a_pinned_directory() {
        let root = tempfile::tempdir().unwrap();
        let adsp = processor(root.path(), 0, ADSP, "offline");
        let selected = select_at(root.path(), ADSP).unwrap();
        let retained = root.path().join("retired-adsp");
        assert!(adsp.starts_with(root.path()) && retained.starts_with(root.path()));
        fs::rename(&adsp, &retained).unwrap();
        let replacement = processor(root.path(), 0, MSS, "offline");
        assert!(matches!(
            start_selected(selected, ADSP).unwrap(),
            Started::Requested(_)
        ));
        assert_eq!(
            fs::read_to_string(retained.join("state")).unwrap(),
            "startne\n"
        );
        assert_eq!(
            fs::read_to_string(replacement.join("state")).unwrap(),
            "offline\n"
        );
    }

    #[test]
    fn an_identity_change_stops_before_opening_the_state_for_writing() {
        let root = tempfile::tempdir().unwrap();
        let node = processor(root.path(), 0, ADSP, "offline");
        let selected = select_at(root.path(), ADSP).unwrap();
        fs::write(node.join("name"), format!("{MSS}\n")).unwrap();
        assert!(start_selected(selected, ADSP).is_err());
        assert_eq!(fs::read_to_string(node.join("state")).unwrap(), "offline\n");
    }

    #[test]
    fn a_substituted_state_link_never_writes_the_other_processor() {
        let root = tempfile::tempdir().unwrap();
        let adsp = processor(root.path(), 0, ADSP, "offline");
        let mss = processor(root.path(), 1, MSS, "offline");
        let selected = select_at(root.path(), ADSP).unwrap();
        let state = adsp.join("state");
        let old = adsp.join("state-retained");
        assert!(state.starts_with(root.path()) && old.starts_with(root.path()));
        fs::rename(&state, &old).unwrap();
        std::os::unix::fs::symlink(mss.join("state"), &state).unwrap();
        assert!(start_selected(selected, ADSP).is_err());
        assert_eq!(fs::read_to_string(old).unwrap(), "offline\n");
        assert_eq!(fs::read_to_string(mss.join("state")).unwrap(), "offline\n");
    }

    #[test]
    fn a_failed_start_only_accepts_the_same_named_active_processor() {
        let root = tempfile::tempdir().unwrap();
        let node = processor(root.path(), 0, ADSP, "offline");
        let selected = select_at(root.path(), ADSP).unwrap();
        assert!(
            finish_start(
                selected,
                ADSP,
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            )
            .is_err()
        );
        let selected = select_at(root.path(), ADSP).unwrap();
        fs::write(node.join("state"), "running\n").unwrap();
        assert_eq!(
            finish_start(
                selected,
                ADSP,
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            )
            .unwrap(),
            Started::Running(node.clone())
        );
        let selected = select_at(root.path(), ADSP).unwrap();
        fs::write(node.join("name"), format!("{MSS}\n")).unwrap();
        assert!(
            finish_start(
                selected,
                ADSP,
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(node.join("state")).unwrap(), "running\n");
    }

    #[test]
    fn dropping_the_dispatch_handle_returns_while_the_driver_is_blocked() {
        let key = tempfile::tempdir().unwrap();
        let key = key.path().to_string_lossy().into_owned();
        let (entered, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (detached, returned) = mpsc::channel();
        let dispatcher = thread::spawn(move || {
            let handle = spawn_once(key, move || {
                entered.send(()).unwrap();
                let _ = blocked.recv_timeout(Duration::from_secs(10));
            })
            .unwrap()
            .unwrap();
            drop(handle);
            detached.send(()).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        let result = returned.recv_timeout(Duration::from_secs(2));
        // Release even on a failed assertion, so the test never strands a
        // worker or turns a joining regression into an unbounded suite hang.
        let _ = release.send(());
        dispatcher.join().unwrap();
        assert!(result.is_ok(), "dropping the handle waited for the driver");
    }

    #[test]
    fn an_inflight_start_is_single_flight_and_does_not_join_the_caller() {
        let key = tempfile::tempdir().unwrap();
        let key = key.path().to_string_lossy().into_owned();
        let (entered, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let handle = spawn_once(key.clone(), move || {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(10)).unwrap();
        })
        .unwrap()
        .unwrap();
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            spawn_once(key.clone(), || panic!("duplicate start ran"))
                .unwrap()
                .is_none()
        );
        release.send(()).unwrap();
        handle.join().unwrap();
        let next = spawn_once(key, || {}).unwrap().unwrap();
        next.join().unwrap();
    }
}
