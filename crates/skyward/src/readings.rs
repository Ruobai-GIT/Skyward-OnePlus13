//! The phone's readings taken on a thread of their own, so the screen keeps
//! up: the battery's driver takes milliseconds to answer each read.

use anyhow::{Context, Result};
use skyward_config::DeviceConfig;
use skyward_info::{Battery, DeviceInfo};
use skyward_sys::worker::{self, Told};
use std::os::fd::RawFd;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// The battery is read this often, and at once when asked; all the
/// readings every so many times instead.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BATTERY_EVERY: Duration = Duration::from_secs(1);
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const ALL_EVERY: u32 = 30;

pub enum Reading {
    /// The battery, and when reading it started and finished. Sent for
    /// every sample, before any All result from that same sample.
    Battery(Result<Option<Battery>>, Instant, Instant),
    /// All the readings with the battery already sent separately, and the
    /// shared sample's start time, even when collecting the details failed.
    All(Box<Result<DeviceInfo>>, Instant),
}

// The sampler is shared with host tests; this worker is driven by Android UI.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub struct Readings {
    taken: Told<Reading>,
    asks: Sender<()>,
}

/// Take one sample, publishing its battery before collecting any details.
/// Gives whether the listener still accepts readings.
fn sample_once(
    include_all: bool,
    read_battery: impl FnOnce() -> Result<Option<Battery>>,
    collect_details: impl FnOnce(Option<Battery>) -> Result<DeviceInfo>,
    mut emit: impl FnMut(Reading) -> bool,
) -> bool {
    let at = Instant::now();
    let battery = read_battery();
    let finished = Instant::now();
    // Keep the original all-read failure semantics without sampling twice
    // or holding the battery behind details. Battery keeps the original error.
    let all_battery = include_all.then(|| {
        battery.as_ref().map(Clone::clone).map_err(|error| anyhow::anyhow!("{error:#}"))
    });
    if !emit(Reading::Battery(battery, at, finished)) {
        return false;
    }
    if let Some(battery) = all_battery {
        let all = battery.and_then(collect_details);
        if !emit(Reading::All(Box::new(all), at)) {
            return false;
        }
    }
    true
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl Readings {
    /// Start taking the readings of the phone `cfg` describes, the first a
    /// second from now. The thread ends once the screen lets them go.
    pub fn start(cfg: &DeviceConfig) -> Result<Readings> {
        let (tell, taken) = worker::telling().context("make the readings' wake pipe")?;
        let (asks, asked) = mpsc::channel::<()>();
        let cfg = cfg.clone();
        thread::Builder::new()
            .name("readings".into())
            .spawn(move || {
                let mut ticks = 0u32;
                loop {
                    let at_once = match asked.recv_timeout(BATTERY_EVERY) {
                        Ok(()) => {
                            while asked.try_recv().is_ok() {}
                            true
                        }
                        Err(RecvTimeoutError::Timeout) => false,
                        Err(RecvTimeoutError::Disconnected) => return,
                    };
                    if !at_once {
                        ticks += 1;
                    }
                    if !sample_once(
                        !at_once && ticks.is_multiple_of(ALL_EVERY),
                        skyward_info::battery_now,
                        |battery| skyward_info::collect_with(&cfg, battery),
                        |reading| tell.tell(reading),
                    ) {
                        return;
                    }
                }
            })
            .context("start the readings thread")?;
        Ok(Readings { taken, asks })
    }

    /// Readable while readings wait.
    pub fn fd(&self) -> RawFd {
        self.taken.fd()
    }

    /// Read the battery at once.
    pub fn ask(&self) {
        self.asks.send(()).expect("the readings thread runs while its readings are taken");
    }

    /// The readings taken since the last call.
    pub fn taken(&self) -> Vec<Reading> {
        self.taken.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::battery_observer::{Observer, State};
    use skyward_info::{Boot, Charge, Cpu, Storage};
    use std::cell::Cell;
    use std::io;
    use std::sync::mpsc::TryRecvError;

    fn battery(temp: Option<i32>) -> Battery {
        Battery {
            level: 47,
            charge: Charge::Discharging,
            temp,
            health: Some("Good".into()),
            cycles: Some(12),
            design: Some(5_000_000),
            full: Some(4_800_000),
            voltage: Some(3_900_000),
            quick: false,
            plugged: false,
        }
    }

    fn details(battery: Option<Battery>) -> DeviceInfo {
        DeviceInfo {
            model: "battery pipeline fixture".into(),
            codename: "PJZ110".into(),
            soc: None,
            cpu: Cpu { cores: 8, max_khz: None },
            ram_kib: 8_000_000,
            panel: None,
            screen: None,
            os_version: None,
            android: None,
            locale: None,
            time_zone: None,
            security_patch: None,
            kernel: "fixture".into(),
            storage: Storage { total: 0, free: None },
            battery,
            slot: None,
            snapshot: skyward_vab::SnapshotState::None,
            boot: Boot { unlocked: None, verified: None },
        }
    }

    #[test]
    fn all_sample_reads_once_and_publishes_battery_before_details() {
        let (tell, taken) = worker::telling().unwrap();
        let reads = Cell::new(0);
        let collections = Cell::new(0);
        let read_returned = Cell::new(None);
        let details_started = Cell::new(None);
        let expected = Some(battery(Some(315)));
        assert!(sample_once(
            true,
            || {
                reads.set(reads.get() + 1);
                read_returned.set(Some(Instant::now()));
                Ok(expected.clone())
            },
            |battery| {
                details_started.set(Some(Instant::now()));
                collections.set(collections.get() + 1);
                assert_eq!(battery, expected);
                Ok(details(battery))
            },
            |reading| tell.tell(reading),
        ));

        let events = taken.take();
        assert_eq!(reads.get(), 1);
        assert_eq!(collections.get(), 1);
        assert_eq!(events.len(), 2);
        let Reading::Battery(Ok(value), at, finished) = &events[0] else {
            panic!("the first event must be the sampled battery");
        };
        assert_eq!(value, &expected);
        assert!(*at <= read_returned.get().unwrap());
        assert!(read_returned.get().unwrap() <= *finished);
        assert!(*finished <= details_started.get().unwrap());
        let Reading::All(all, all_at) = &events[1] else {
            panic!("details must follow the battery");
        };
        assert_eq!(all_at, at);
        assert_eq!(all.as_ref().as_ref().unwrap().battery, expected);
    }

    #[test]
    fn battery_is_receivable_while_details_wait_and_then_fail() {
        let (tell, taken) = worker::telling().unwrap();
        let (entered, entering) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel::<()>(1);
        let (done, completed) = mpsc::sync_channel(1);
        let sample = thread::spawn(move || {
            let accepting = sample_once(
                true,
                || Ok(Some(battery(Some(302)))),
                |_| {
                    let _ = entered.send(Instant::now());
                    let _ = released.recv();
                    Err(anyhow::anyhow!("details fixture failed after release"))
                },
                |reading| tell.tell(reading),
            );
            let _ = done.send(());
            accepting
        });

        let details_started = entering.recv_timeout(Duration::from_secs(5));
        let before_release = taken.take();
        let before_done = completed.try_recv();
        // Release and join before any assertion: a failing ordering check must
        // also free the sampling thread. Disconnecting releases recv on error.
        drop(release);
        let accepting = sample.join();
        let after_release = taken.take();

        let details_started = details_started.expect("details should reach the channel gate");
        assert!(matches!(before_done, Err(TryRecvError::Empty)));
        assert!(accepting.expect("sampling thread should finish after gate release"));
        assert_eq!(before_release.len(), 1, "battery must be available before details finish");
        let Reading::Battery(Ok(Some(value)), at, finished) = &before_release[0] else {
            panic!("the queued event must be the successful battery");
        };
        assert_eq!(value.temp, Some(302));
        assert!(*at <= *finished);
        assert!(*finished <= details_started);
        assert_eq!(after_release.len(), 1);
        let Reading::All(all, all_at) = &after_release[0] else {
            panic!("only the details result should arrive after release");
        };
        assert_eq!(all_at, at);
        assert_eq!(all.as_ref().as_ref().unwrap_err().to_string(), "details fixture failed after release");
    }

    #[test]
    fn battery_failure_keeps_its_error_and_skips_details_but_still_emits_all() {
        let (tell, taken) = worker::telling().unwrap();
        let reads = Cell::new(0);
        let collections = Cell::new(0);
        let error = anyhow::Error::new(io::Error::new(io::ErrorKind::PermissionDenied, "battery fixture denied"))
            .context("battery fixture context");
        let expected_chain = format!("{error:#}");
        assert!(sample_once(
            true,
            || {
                reads.set(reads.get() + 1);
                Err(error)
            },
            |battery| {
                collections.set(collections.get() + 1);
                Ok(details(battery))
            },
            |reading| tell.tell(reading),
        ));

        let events = taken.take();
        assert_eq!(reads.get(), 1);
        assert_eq!(collections.get(), 0);
        assert_eq!(events.len(), 2);
        let Reading::Battery(Err(error), at, finished) = &events[0] else {
            panic!("battery failure must still be the first event");
        };
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(format!("{error:#}"), expected_chain);
        assert!(*at <= *finished);
        let Reading::All(all, all_at) = &events[1] else {
            panic!("the failed all result must follow the battery failure");
        };
        assert_eq!(all_at, at);
        assert_eq!(format!("{:#}", all.as_ref().as_ref().unwrap_err()), expected_chain);
    }

    #[test]
    fn battery_only_sample_never_collects_or_emits_all() {
        let (tell, taken) = worker::telling().unwrap();
        let reads = Cell::new(0);
        let collections = Cell::new(0);
        assert!(sample_once(
            false,
            || {
                reads.set(reads.get() + 1);
                Ok(None)
            },
            |battery| {
                collections.set(collections.get() + 1);
                Ok(details(battery))
            },
            |reading| tell.tell(reading),
        ));

        let events = taken.take();
        assert_eq!(reads.get(), 1);
        assert_eq!(collections.get(), 0);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Reading::Battery(Ok(None), _, _)));
    }

    #[test]
    fn a_gone_listener_stops_before_collecting_details() {
        let (tell, taken) = worker::telling().unwrap();
        drop(taken);
        let collections = Cell::new(0);
        assert!(!sample_once(
            true,
            || Ok(Some(battery(None))),
            |battery| {
                collections.set(collections.get() + 1);
                Ok(details(battery))
            },
            |reading| tell.tell(reading),
        ));
        assert_eq!(collections.get(), 0);
    }

    #[test]
    fn a_listener_that_rejects_all_stops_the_sample() {
        let (tell, taken) = worker::telling().unwrap();
        let mut listener = Some(taken);
        assert!(!sample_once(
            true,
            || Ok(None),
            |battery| Ok(details(battery)),
            |reading| {
                if matches!(&reading, Reading::All(_, _)) {
                    drop(listener.take());
                }
                tell.tell(reading)
            },
        ));
        assert!(listener.is_none());
    }

    #[test]
    fn sampled_readings_drive_availability_and_temperature_recovery() {
        let (tell, taken) = worker::telling().unwrap();
        let samples = [
            Ok(None),
            Ok(None),
            Err(anyhow::anyhow!("battery fixture failed")),
            Err(anyhow::anyhow!("battery fixture still failed")),
            Ok(Some(battery(None))),
            Ok(Some(battery(None))),
            Ok(Some(battery(Some(310)))),
            Ok(Some(battery(Some(320)))),
            Ok(Some(battery(None))),
            Ok(Some(battery(Some(330)))),
            Ok(None),
            Ok(Some(battery(Some(340)))),
        ];
        let collections = Cell::new(0);
        for battery in samples {
            assert!(sample_once(
                false,
                || battery,
                |battery| {
                    collections.set(collections.get() + 1);
                    Ok(details(battery))
                },
                |reading| tell.tell(reading),
            ));
        }

        let mut observer = Observer::default();
        let mut transitions = Vec::new();
        let events = taken.take();
        assert_eq!(events.len(), 12);
        assert_eq!(collections.get(), 0);
        for reading in events {
            let Reading::Battery(battery, at, finished) = reading else {
                panic!("battery-only samples should have no All events");
            };
            let state = match battery.as_ref() {
                Ok(Some(value)) => State::Ok { temperature: value.temp.is_some() },
                Ok(None) => State::Absent,
                Err(_) => State::Error,
            };
            let consumed = Instant::now();
            if let Some(event) = observer.observe(state, at, finished, consumed) {
                assert_eq!(event.read_elapsed, finished.duration_since(at));
                assert_eq!(event.queue_elapsed, consumed.duration_since(finished));
                transitions.push((event.previous, event.current));
            }
        }
        let without_temp = State::Ok { temperature: false };
        let with_temp = State::Ok { temperature: true };
        assert_eq!(
            transitions,
            [
                (None, State::Absent),
                (Some(State::Absent), State::Error),
                (Some(State::Error), without_temp),
                (Some(without_temp), with_temp),
                (Some(with_temp), without_temp),
                (Some(without_temp), with_temp),
                (Some(with_temp), State::Absent),
                (Some(State::Absent), with_temp),
            ],
        );
    }
}
