// This harness compiles the production Worker and Station command/report methods
// unchanged. The real skyward-sys worker supplies threads, pipes and channels.
// Only the driver/supplicant/network boundary is replaced with a gated adapter.
#![allow(dead_code, non_camel_case_types)]
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, atomic::{AtomicBool, Ordering}, mpsc};
use std::time::{Duration, Instant};
type Result<T> = std::result::Result<T, String>;
trait Context<T> {
    fn context(self, message: &str) -> Result<T>;
    fn with_context(self, message: impl FnOnce() -> String) -> Result<T>;
}
impl<T, E: std::fmt::Display> Context<T> for std::result::Result<T, E> {
    fn context(self, message: &str) -> Result<T> {
        self.map_err(|error| format!("{message}: {error}"))
    }
    fn with_context(self, message: impl FnOnce() -> String) -> Result<T> {
        self.map_err(|error| format!("{}: {error}", message()))
    }
}
macro_rules! ensure {
    ($condition:expr, $message:literal $(,)?) => {
        if !$condition { return Err($message.into()); }
    };
}
mod libc {
    // Linux poll/pipe ABI, used by the unchanged production worker transport.
    #[repr(C)]
    pub struct pollfd { pub fd: i32, pub events: i16, pub revents: i16 }
    pub type nfds_t = usize;
    pub const POLLIN: i16 = 1;
    pub const O_CLOEXEC: i32 = 0o2000000;
    pub const O_NONBLOCK: i32 = 0o4000;
    unsafe extern "C" {
        pub fn poll(fds: *mut pollfd, count: nfds_t, timeout: i32) -> i32;
        pub fn pipe2(fds: *mut i32, flags: i32) -> i32;
        pub fn read(fd: i32, buffer: *mut std::ffi::c_void, count: usize) -> isize;
        pub fn write(fd: i32, buffer: *const std::ffi::c_void, count: usize) -> isize;
    }
}
mod wlan_support {
    use super::Result;
    use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
    START_REQUESTS
}
mod skyward_sys {
    pub fn kmsg(_: &str) -> super::Result<()> { Ok(()) }
    pub mod worker {
        WORKER_TRANSPORT
    }
}
use skyward_sys::worker::{self, Teller};
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Power { #[default] Off, Starting, On, Failed(String) }
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Wlan { power: Power, joined: Option<Joined> }
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Traffic { rx: u64, tx: u64 }
#[derive(Clone, Debug, PartialEq, Eq)]
struct Joined { ssid: Vec<u8>, name: String, security: Security, stage: Stage }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Security;
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage { Joining, Failed }
COMMAND_DECLARATION
REPORT_DECLARATION
enum Inbox {
    Command(wlan_support::StartRequest, Command),
    Address(u64, Result<()>),
    Reach(u64, ()),
    End,
}
WORKER_DECLARATION
impl Worker {
    WORKER_START
    WORKER_SEND
    WORKER_FD
    WORKER_TOLD
}
impl Drop for Worker { WORKER_DROP }
#[derive(Clone)]
struct Config { interface: String, driver: Arc<Driver> }
impl Config { fn permitted(&self) -> bool { false } }
type Servers = ();
struct Running { request: wlan_support::StartRequest, monitor: Control, control: Control, child: () }
struct Control;
impl Control {
    fn fd(&self) -> RawFd { -1 }
    fn ask(&self, _: &str) -> Result<String> { Ok("OK".into()) }
    fn order(&self, _: &str) -> Result<()> { Ok(()) }
}
mod iface { pub fn set_up(_: &str, _: bool) -> super::Result<()> { Ok(()) } }
fn end(_: &mut (), _: Option<&Control>) {}
STATION_DECLARATION
impl Station {
    STATION_RUN
    STATION_COMMAND
    STATION_ON
    STATION_OFF
    STATION_REPORT
    // The following adapters are below the command/report seam: hardware
    // startup/teardown and unsolicited network events, not report logic.
    fn next(&self) -> Option<Instant> { None }
    fn listen(&mut self) {}
    fn timers(&mut self) {}
    fn addressed(&mut self, _: u64, _: Result<()>) {}
    fn reached(&mut self, _: u64, _: ()) {}
    fn unaddress(&mut self) {}
    fn join(&self, _: &Joined, _: &str) -> Result<()> { unreachable!() }
    fn lost(&mut self, _: String) { unreachable!() }
    fn start(&self, request: &wlan_support::StartRequest) -> Result<Running> {
        self.cfg.driver.sessions.lock().unwrap().push((request.clone(), self.tell.clone()));
        self.cfg.driver.entered.send(()).unwrap();
        let mut ready = self.cfg.driver.ready.lock().unwrap();
        loop {
            if let Err(error) = request.check() {
                self.cfg.driver.cancelled.send(()).unwrap();
                return Err(error);
            }
                match *ready {
                    1 => {
                        *ready = 0;
                        return Ok(Running { request: request.clone(), monitor: Control, control: Control, child: () });
                    }
                    2 => {
                        *ready = 0;
                        return Err("supplicant did not answer PING".into());
                    }
                    _ => {}
                }
            ready = self.cfg.driver.changed.wait_timeout(ready, Duration::from_millis(5)).unwrap().0;
        }
    }
}
struct Driver {
    ready: Mutex<u8>,
    changed: Condvar,
    entered: mpsc::Sender<()>,
    cancelled: mpsc::Sender<()>,
    sessions: Mutex<Vec<(wlan_support::StartRequest, Teller<Report>)>>,
}
struct Phone {
    worker: Worker,
    driver: Arc<Driver>,
    entered: mpsc::Receiver<()>,
    cancelled: mpsc::Receiver<()>,
}
impl Phone {
    fn new() -> Self { Self::with_permission(true) }
    fn with_permission(allowed: bool) -> Self {
        let (entered, starts) = mpsc::channel();
        let (cancelled, cancels) = mpsc::channel();
        let driver = Arc::new(Driver { ready: Mutex::new(0), changed: Condvar::new(), entered, cancelled, sessions: Mutex::new(Vec::new()) });
        let config = Config { interface: "wlan0".into(), driver: driver.clone() };
        let worker = Worker::start(config, Vec::new(), None, (), allowed).unwrap();
        Self { worker, driver, entered: starts, cancelled: cancels }
    }
    fn started(&self) { self.entered.recv_timeout(Duration::from_secs(5)).expect("driver start"); }
    fn cancelled(&self) { self.cancelled.recv_timeout(Duration::from_secs(5)).expect("driver cancellation"); }
    fn release(&self) {
        *self.driver.ready.lock().unwrap() = 1;
        self.driver.changed.notify_all();
    }
    fn fail(&self) {
        *self.driver.ready.lock().unwrap() = 2;
        self.driver.changed.notify_all();
    }
    fn startup_result(&self) -> Wlan {
        // Starting is a valid observable report. Do not mistake its delivery
        // ahead of the worker's completion for the terminal startup result.
        loop {
            let wlan = self.next_wlan();
            if wlan.power != Power::Starting {
                return wlan;
            }
        }
    }
    fn next_wlan(&self) -> Wlan {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let (Some(wlan), _) = self.worker.told() { return wlan; }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no current WLAN state reached Worker::told");
            let mut ready = libc::pollfd { fd: self.worker.fd(), events: libc::POLLIN, revents: 0 };
            let result = unsafe { libc::poll(&mut ready, 1, left.as_millis().min(i32::MAX as u128) as i32) };
            assert!(result >= 0, "poll reports: {}", std::io::Error::last_os_error());
        }
    }
}
#[test]
fn experimental_power_stays_off_without_initial_permission() {
    let phone = Phone::with_permission(false);
    phone.worker.send(Command::Off);
    assert_eq!(phone.next_wlan().power, Power::Off);
    phone.worker.send(Command::On);
    assert_eq!(phone.next_wlan().power, Power::Off,
        "power does not grant experimental driver access");
    assert!(phone.driver.sessions.lock().unwrap().is_empty(),
        "a denied On never reaches the hardware startup adapter");
}

#[test]
fn permission_never_starts_power_and_revocation_cancels_the_reopened_startup() {
    let phone = Phone::with_permission(false);
    phone.worker.send(Command::Permission(true));
    assert_eq!(phone.next_wlan().power, Power::Off);
    assert!(phone.driver.sessions.lock().unwrap().is_empty(), "granting permission does not start hardware");
    phone.worker.send(Command::On);
    phone.started();
    phone.fail();
    phone.started();
    phone.worker.send(Command::Permission(false));
    phone.cancelled();
    assert_eq!(phone.next_wlan().power, Power::Off);
    assert_eq!(phone.driver.sessions.lock().unwrap().len(), 2);
    assert!(phone.entered.try_recv().is_err(), "revocation stops the third attempt");
    phone.worker.send(Command::On);
    assert_eq!(phone.next_wlan().power, Power::Off, "power does not restore a revoked grant");
    phone.worker.send(Command::Permission(true));
    assert_eq!(phone.next_wlan().power, Power::Off);
    phone.worker.send(Command::On);
    phone.started();
    phone.release();
    assert_eq!(phone.startup_result().power, Power::On);
}

#[test]
fn backlogged_old_permission_commands_do_not_restore_a_revoked_grant() {
    let phone = Phone::new();
    phone.worker.send(Command::On);
    phone.started();
    // The busy hardware adapter holds the worker while these commands queue.
    phone.worker.send(Command::Permission(true));
    phone.worker.send(Command::Permission(false));
    phone.worker.send(Command::On);
    phone.cancelled();
    assert_eq!(phone.next_wlan().power, Power::Off);
    assert_eq!(phone.driver.sessions.lock().unwrap().len(), 1,
        "an old grant and a new On cannot resurrect revoked permission");
}

#[test]
fn whole_startup_reopens_after_failure_and_succeeds_on_the_third_attempt() {
    let phone = Phone::new();
    phone.worker.send(Command::On);
    phone.started();
    phone.fail();
    phone.started();
    phone.fail();
    phone.started();
    phone.release();
    assert_eq!(phone.startup_result().power, Power::On);
    assert_eq!(phone.driver.sessions.lock().unwrap().len(), 3);
}

#[test]
fn whole_startup_stops_after_three_failures_including_the_first_attempt() {
    let phone = Phone::new();
    phone.worker.send(Command::On);
    for _ in 0..3 {
        phone.started();
        phone.fail();
    }
    assert!(matches!(phone.startup_result().power, Power::Failed(_)));
    assert_eq!(phone.driver.sessions.lock().unwrap().len(), 3);
    assert!(phone.entered.try_recv().is_err(), "no fourth startup is admitted");
}

#[test]
fn off_during_a_reopened_startup_cancels_the_remaining_attempts() {
    let phone = Phone::new();
    phone.worker.send(Command::On);
    phone.started();
    phone.fail();
    phone.started();
    phone.worker.send(Command::Off);
    phone.cancelled();
    assert_eq!(phone.next_wlan().power, Power::Off);
    assert_eq!(phone.driver.sessions.lock().unwrap().len(), 2);
    assert!(phone.entered.try_recv().is_err());
}

#[test]
fn completed_off_is_reported_and_the_next_on_reports_starting() {
    let phone = Phone::new();
    phone.worker.send(Command::On);
    phone.started();
    // Leave Starting queued, then cancel the physical startup from the UI.
    phone.worker.send(Command::Off);
    phone.cancelled();
    assert_eq!(phone.next_wlan().power, Power::Off,
        "completed Off but queued report restored stale Starting");
    phone.worker.send(Command::On);
    phone.started();
    assert_eq!(phone.next_wlan().power, Power::Starting);
    phone.release();
    assert_eq!(phone.next_wlan().power, Power::On);
}

#[test]
fn on_off_on_with_backlogged_old_states_and_traffic_keeps_the_current_report() {
    let phone = Phone::new();
    phone.worker.send(Command::On);
    phone.started();
    phone.worker.send(Command::Off);
    phone.worker.send(Command::On);
    phone.cancelled();
    phone.started();
    let (old, sender) = phone.driver.sessions.lock().unwrap()[0].clone();
    // Delayed transport deliveries trail the new Starting in the same drain.
    for power in [Power::Starting, Power::On, Power::Failed("old session".into())] {
        assert!(sender.tell(Report::Wlan(old.clone(), Wlan { power, joined: None })));
    }
    assert!(sender.tell(Report::Traffic(old.clone(), Traffic { rx: 999, tx: 999 })));
    let (wlan, traffic) = phone.worker.told();
    assert_eq!(wlan.map(|w| w.power), Some(Power::Starting));
    assert_eq!(traffic, None, "old Traffic must be discarded in the same batch");
    assert_eq!(phone.worker.told(), (None, None), "one drain consumes the accumulated reports");
    phone.release();
    assert_eq!(phone.next_wlan().power, Power::On);

    let (current, sender) = phone.driver.sessions.lock().unwrap()[1].clone();
    assert!(sender.tell(Report::Traffic(current.clone(), Traffic { rx: 11, tx: 22 })));
    assert!(sender.tell(Report::Traffic(old.clone(), Traffic { rx: 888, tx: 888 })));
    assert_eq!(phone.worker.told(), (None, Some(Traffic { rx: 11, tx: 22 })));
    phone.worker.send(Command::Off);
    assert_eq!(phone.next_wlan().power, Power::Off);
    assert!(sender.tell(Report::Wlan(current.clone(), Wlan { power: Power::On, joined: None })));
    assert!(sender.tell(Report::Traffic(current, Traffic { rx: 777, tx: 777 })));
    assert_eq!(phone.worker.told(), (None, None), "the completed Off owns subsequent consumption");
}

#[test]
fn a_new_off_is_acknowledged_even_when_the_previous_report_is_also_off() {
    let phone = Phone::new();
    phone.worker.send(Command::Off);
    assert_eq!(phone.next_wlan().power, Power::Off);
    phone.worker.send(Command::Off);
    assert_eq!(phone.next_wlan().power, Power::Off,
        "same-valued Off in a newer request still needs its own completion");
    assert_eq!(phone.worker.told(), (None, None));
}
