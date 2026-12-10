//! Sparse observations of background battery availability, independent of I/O.

use std::time::{Duration, Instant};

/// Only availability belongs in the tracker: battery values and error details
/// stay with the caller, so changing level or temperature never adds noise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Absent,
    Error,
    Ok { temperature: bool },
}

// These format observations for the Android runtime log, outside host test builds.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl State {
    pub(crate) fn result(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Error => "error",
            Self::Ok { .. } => "ok",
        }
    }

    pub(crate) fn temperature(self) -> bool {
        matches!(self, Self::Ok { temperature: true })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Transition {
    pub(crate) previous: Option<State>,
    pub(crate) current: State,
    pub(crate) read_elapsed: Duration,
    pub(crate) queue_elapsed: Duration,
}

#[derive(Default)]
pub(crate) struct Observer {
    previous: Option<State>,
}

impl Observer {
    /// Observe every background sample, even when it will not replace the
    /// displayed details. Synchronous refreshes are outside this observer.
    pub(crate) fn observe(
        &mut self,
        current: State,
        read_started: Instant,
        read_finished: Instant,
        now: Instant,
    ) -> Option<Transition> {
        let previous = self.previous.replace(current);
        if previous == Some(current) {
            return None;
        }
        Some(Transition {
            previous,
            current,
            read_elapsed: read_finished.duration_since(read_started),
            queue_elapsed: now.duration_since(read_finished),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_and_temperature_recover_without_repeating_stable_states() {
        let mut observer = Observer::default();
        let now = Instant::now();
        let mut observe = |state| {
            observer.observe(state, now, now, now).map(|event| (event.previous, event.current))
        };
        let without_temp = State::Ok { temperature: false };
        let with_temp = State::Ok { temperature: true };

        assert_eq!(observe(State::Absent), Some((None, State::Absent)));
        assert_eq!(observe(State::Absent), None);
        assert_eq!(observe(without_temp), Some((Some(State::Absent), without_temp)));
        assert_eq!(observe(without_temp), None);
        assert_eq!(observe(with_temp), Some((Some(without_temp), with_temp)));
        assert_eq!(observe(with_temp), None);
        assert_eq!(observe(without_temp), Some((Some(with_temp), without_temp)));
        assert_eq!(observe(with_temp), Some((Some(without_temp), with_temp)));
        assert_eq!(observe(State::Absent), Some((Some(with_temp), State::Absent)));
        assert_eq!(observe(State::Error), Some((Some(State::Absent), State::Error)));
        assert_eq!(observe(State::Error), None);
        assert_eq!(observe(with_temp), Some((Some(State::Error), with_temp)));
        assert_eq!(observe(with_temp), None);
        assert_eq!(observe(State::Error), Some((Some(with_temp), State::Error)));
        assert_eq!(observe(State::Error), None);
    }

    #[test]
    fn sampling_time_and_queue_time_have_separate_boundaries() {
        let mut observer = Observer::default();
        let started = Instant::now();
        let finished = started + Duration::from_millis(7);
        let consumed = finished + Duration::from_millis(43);
        let state = State::Ok { temperature: false };
        let first = observer.observe(state, started, finished, consumed).unwrap();
        assert_eq!(first.previous, None);
        assert_eq!(first.read_elapsed, Duration::from_millis(7));
        assert_eq!(first.queue_elapsed, Duration::from_millis(43));

        // A long queue wait alone does not produce another transition.
        assert_eq!(observer.observe(state, started, finished, consumed + Duration::from_secs(2)), None);
        let next_started = consumed + Duration::from_secs(3);
        let next_finished = next_started + Duration::from_millis(11);
        let next_consumed = next_finished + Duration::from_millis(29);
        let lost = observer.observe(State::Error, next_started, next_finished, next_consumed).unwrap();
        assert_eq!(lost.previous, Some(state));
        assert_eq!(lost.read_elapsed, Duration::from_millis(11));
        assert_eq!(lost.queue_elapsed, Duration::from_millis(29));
    }

    #[test]
    fn first_sample_is_reported_once_for_every_outcome() {
        let now = Instant::now();
        for state in [State::Absent, State::Error, State::Ok { temperature: false }, State::Ok { temperature: true }] {
            let mut observer = Observer::default();
            assert_eq!(
                observer.observe(state, now, now, now),
                Some(Transition {
                    previous: None,
                    current: state,
                    read_elapsed: Duration::ZERO,
                    queue_elapsed: Duration::ZERO,
                })
            );
            assert_eq!(observer.observe(state, now, now, now), None);
        }
    }
}
