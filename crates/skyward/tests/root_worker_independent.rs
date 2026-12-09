//! Independent public-boundary checks of the production Root worker.
//! Fixtures stay in temporary directories; only AccessProbe controls scheduling.

#[path = "../src/root_modules.rs"]
mod root_modules;

use root_modules::{AccessProbe, SubmitError, Worker};
use skyward_root_modules::RootModules;
use skyward_ui::app::{
    RootAccess, RootFailure, RootOperation, RootOutcome, RootReport, RootRequestId, RootTask,
};
use std::fs;
use std::os::fd::RawFd;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);

struct BlockingProbe {
    entered: Option<Sender<ThreadId>>,
    release: Receiver<()>,
}

impl AccessProbe for BlockingProbe {
    fn check(&mut self) -> RootAccess {
        if let Some(entered) = self.entered.take() {
            entered.send(thread::current().id()).unwrap();
            self.release
                .recv()
                .expect("the controller releases the first task");
        }
        writable_access()
    }
}

struct ReleaseOnDrop(Option<Sender<()>>);

impl ReleaseOnDrop {
    fn release(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.release();
    }
}

fn blocking_probe() -> (BlockingProbe, Receiver<ThreadId>, Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    (
        BlockingProbe {
            entered: Some(entered_tx),
            release: release_rx,
        },
        entered_rx,
        release_tx,
    )
}

fn writable_access() -> RootAccess {
    RootAccess::Mounted {
        read_only: false,
        ce_unlocked: false,
    }
}

fn task(sequence: u64, operation: RootOperation) -> RootTask {
    RootTask {
        id: RootRequestId {
            epoch: 31,
            sequence,
        },
        operation,
    }
}

fn module(root: &Path, name: &str) {
    let directory = root.join(name);
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("module.prop"),
        format!("id={name}\nname={name}\n"),
    )
    .unwrap();
    fs::write(directory.join("payload"), b"unchanged module payload\0\xff").unwrap();
}

fn readable(fd: RawFd, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let milliseconds = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut waited = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut waited, 1, milliseconds) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        assert_eq!(ready, 1, "the production wake fd must become readable");
        assert_ne!(waited.revents & libc::POLLIN, 0, "expected a report wakeup");
        return;
    }
}

fn reports(worker: &mut Worker, count: usize) -> Vec<RootReport> {
    let deadline = Instant::now() + WAIT;
    let mut received = Vec::new();
    while received.len() < count {
        readable(
            worker.fd(),
            deadline.saturating_duration_since(Instant::now()),
        );
        assert!(worker.busy(), "uncollected reports keep the worker busy");
        received.extend(worker.take());
    }
    assert_eq!(received.len(), count, "one report for each accepted task");
    received
}

#[test]
fn a_blocked_task_leaves_eight_nonblocking_fifo_slots_and_no_report_for_rejection() {
    let directory = tempfile::tempdir().unwrap();
    module(directory.path(), "alpha");
    let expected: Vec<_> = (1..=9).map(|id| task(id, RootOperation::Scan)).collect();
    let rejected = task(10, RootOperation::Scan);
    let (probe, entered, release) = blocking_probe();
    let mut worker = Worker::start(RootModules::at(directory.path()), probe).unwrap();
    // Declared after the worker, so a failing assertion releases its probe before Drop joins.
    let mut release = ReleaseOnDrop(Some(release));
    worker.submit(expected[0].clone()).unwrap();
    let execution_thread = entered.recv_timeout(WAIT).expect("the first task starts");
    let queued = expected[1..].to_vec();
    let (submitted_tx, submitted_rx) = mpsc::channel();
    let submitter = thread::spawn(move || {
        let accepted: Vec<_> = queued.into_iter().map(|task| worker.submit(task)).collect();
        let rejected = worker.submit(rejected);
        let _ = submitted_tx.send((worker, accepted, rejected));
    });

    // The backend is still held in check(). Receiving this proves submit did not wait for it.
    let submitted = submitted_rx.recv_timeout(WAIT);
    release.release();
    let (mut worker, accepted, rejected) =
        submitted.expect("submit must return while I/O is blocked");
    submitter.join().unwrap();
    assert_ne!(execution_thread, thread::current().id());
    assert_eq!(accepted.len(), 8);
    assert!(
        accepted.iter().all(Result::is_ok),
        "all eight waiting slots are usable"
    );
    assert!(
        matches!(rejected, Err(SubmitError::Full)),
        "the tenth task is rejected"
    );

    let received = reports(&mut worker, 9);
    assert_eq!(
        received
            .iter()
            .map(|report| &report.task)
            .collect::<Vec<_>>(),
        expected.iter().collect::<Vec<_>>()
    );
    for report in received {
        assert_eq!(report.access, writable_access());
        let RootOutcome::Scanned(snapshot) = report.result.unwrap() else {
            panic!("scan must return a scanned snapshot");
        };
        assert_eq!(snapshot.modules.len(), 1);
        assert_eq!(snapshot.modules[0].key.directory(), "alpha");
        assert!(snapshot.issues.is_empty());
    }
    assert!(!worker.busy());
    assert!(worker.take().is_empty());

    // A later accepted task fences the rejected task, exposing any delayed phantom report.
    let fence = task(11, RootOperation::Scan);
    worker.submit(fence.clone()).unwrap();
    let received = reports(&mut worker, 1);
    assert_eq!(received[0].task, fence);
    assert!(matches!(received[0].result, Ok(RootOutcome::Scanned(_))));
    assert!(!worker.busy());
    assert!(worker.take().is_empty());
}

#[test]
fn drop_waits_for_and_drains_accepted_disable_enable_and_remove_operations() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["alpha", "bravo", "charlie"] {
        module(directory.path(), name);
    }
    fs::write(directory.path().join("bravo/disable"), b"previous marker").unwrap();
    let preserved: Vec<_> = ["alpha", "bravo", "charlie"]
        .into_iter()
        .flat_map(|name| {
            ["module.prop", "payload"].map(|file| directory.path().join(name).join(file))
        })
        .map(|path| {
            let contents = fs::read(&path).unwrap();
            (path, contents)
        })
        .collect();
    let store = RootModules::at(directory.path());
    let snapshot = store.scan().unwrap();
    assert_eq!(snapshot.modules.len(), 3);
    assert!(snapshot.issues.is_empty());
    let tasks = [
        task(
            1,
            RootOperation::SetEnabled {
                key: snapshot.modules[0].key.clone(),
                enabled: false,
            },
        ),
        task(
            2,
            RootOperation::SetEnabled {
                key: snapshot.modules[1].key.clone(),
                enabled: true,
            },
        ),
        task(
            3,
            RootOperation::MarkRemove {
                key: snapshot.modules[2].key.clone(),
            },
        ),
    ];
    let (probe, entered, release) = blocking_probe();
    let mut worker = Worker::start(store.clone(), probe).unwrap();
    let mut release = ReleaseOnDrop(Some(release));
    worker.submit(tasks[0].clone()).unwrap();
    entered
        .recv_timeout(WAIT)
        .expect("the first marker operation is held before I/O");
    worker.submit(tasks[1].clone()).unwrap();
    worker.submit(tasks[2].clone()).unwrap();
    let (dropping_tx, dropping_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let dropper = thread::spawn(move || {
        dropping_tx.send(()).unwrap();
        drop(worker);
        finished_tx.send(()).unwrap();
    });
    dropping_rx
        .recv_timeout(WAIT)
        .expect("the owner starts dropping the worker");
    let early_return = finished_rx.recv_timeout(Duration::from_millis(200));
    release.release();
    if matches!(early_return, Err(mpsc::RecvTimeoutError::Timeout)) {
        finished_rx
            .recv_timeout(WAIT)
            .expect("Drop finishes after the accepted work is released");
    }
    dropper.join().unwrap();
    assert!(
        matches!(early_return, Err(mpsc::RecvTimeoutError::Timeout)),
        "Drop must wait while accepted I/O is held"
    );

    let after = store.scan().unwrap();
    assert!(after.issues.is_empty());
    let flags: Vec<_> = after
        .modules
        .iter()
        .map(|module| {
            (
                module.key.directory(),
                module.flags.enabled,
                module.flags.pending_remove,
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("alpha", false, false),
            ("bravo", true, false),
            ("charlie", true, true)
        ]
    );
    assert_eq!(
        fs::read(directory.path().join("alpha/disable")).unwrap(),
        b""
    );
    assert!(!directory.path().join("bravo/disable").exists());
    assert_eq!(
        fs::read(directory.path().join("charlie/remove")).unwrap(),
        b""
    );
    for (path, contents) in preserved {
        assert_eq!(
            fs::read(&path).unwrap(),
            contents,
            "preserve {}",
            path.display()
        );
    }
}

struct PanicOnceProbe(bool);

impl AccessProbe for PanicOnceProbe {
    fn check(&mut self) -> RootAccess {
        assert!(!std::mem::take(&mut self.0), "controlled first-probe panic");
        writable_access()
    }
}

#[test]
fn a_probe_panic_reports_once_and_the_next_task_still_reads_the_real_store() {
    let directory = tempfile::tempdir().unwrap();
    module(directory.path(), "alpha");
    let mut worker =
        Worker::start(RootModules::at(directory.path()), PanicOnceProbe(true)).unwrap();
    let failed = task(1, RootOperation::Scan);
    let succeeding = task(2, RootOperation::Scan);
    worker.submit(failed.clone()).unwrap();
    worker.submit(succeeding.clone()).unwrap();

    let received = reports(&mut worker, 2);
    assert_eq!(received[0].task, failed);
    assert!(matches!(&received[0].access, RootAccess::Unknown(message) if !message.is_empty()));
    assert!(
        matches!(&received[0].result, Err(RootFailure::Worker(message)) if !message.is_empty())
    );
    assert_eq!(received[1].task, succeeding);
    assert_eq!(received[1].access, writable_access());
    let Ok(RootOutcome::Scanned(snapshot)) = &received[1].result else {
        panic!("the next accepted task must finish after a caught probe panic");
    };
    assert!(snapshot.issues.is_empty());
    assert_eq!(snapshot.modules.len(), 1);
    assert_eq!(snapshot.modules[0].key.directory(), "alpha");
    assert!(!worker.busy());
    assert!(worker.take().is_empty());
}
