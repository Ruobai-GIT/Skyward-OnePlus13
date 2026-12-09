//! One frame attempt per loop turn, and the wait before taking input.
//!
//! The phone supplies composition and its display commit together; desk tests
//! use the same decision with the real pages and a fallible display target.

use anyhow::Result;
use skyward_ui::app::App;

const RETRY_MS: u64 = 100;

/// A deferred retry leaves the panel as it was until a frame is accepted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Shown,
    Idle,
    Deferred,
}

/// A failed commit remains pending independently of page changes. Keeping
/// that state here leaves the page's composed and lock-screen caches intact.
#[derive(Default)]
pub(crate) struct Frames {
    retry_at: Option<u64>,
    reported: bool,
}

impl Frames {
    /// Attempt at most one frame. Early input may wake poll before a retry
    /// is due; it still gets dispatched, without another display commit.
    pub(crate) fn show(&mut self, app: &mut App, surface_on: bool, now: u64, present: impl FnOnce(&mut App) -> Result<()>) -> Result<Frame> {
        if self.retry_at.is_some_and(|at| now < at) {
            return Ok(Frame::Deferred);
        }
        if !app.take_dirty() && surface_on && self.retry_at.is_none() {
            return Ok(Frame::Idle);
        }
        if let Err(error) = present(app) {
            self.retry_at = Some(now.saturating_add(RETRY_MS));
            return Err(error);
        }
        self.retry_at = None;
        self.reported = false;
        Ok(Frame::Shown)
    }

    /// Report the first error in a burst; a successful commit starts a new
    /// burst. Persistent driver failures do not fill the recovery log.
    pub(crate) fn report_failure(&mut self) -> bool {
        !std::mem::replace(&mut self.reported, true)
    }

    pub(crate) fn timeout(&self, lit: bool, ahead: bool, shown: bool, deadline: Option<u64>, now: u64) -> i32 {
        if let (true, Some(at)) = (lit, self.retry_at) {
            // This remains poll, not sleep: input, workers and uevents can
            // wake the turn sooner. Neither animation nor draw-ahead bypasses
            // display retry pacing while the driver is refusing frames.
            return at.saturating_sub(now).clamp(1, RETRY_MS) as i32;
        }
        let floor = if shown { 0 } else { 1 };
        let until_due = deadline.map(|d| d.saturating_sub(now) as i32);
        if ahead { 0 } else { until_due.map_or(1000, |t| t.clamp(floor, 1000)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyward_info::{Boot, Cpu, DeviceInfo, Storage};
    use skyward_ui::app::{Effect, Key, Keys, Screen};
    use skyward_ui::{Canvas, Fonts, Surface};
    use skyward_vab::SnapshotState;

    #[derive(Default)]
    struct Panel {
        attempts: usize,
        fail: bool,
        shown: Vec<u8>,
    }

    impl Surface for Panel {
        fn size(&self) -> (u32, u32) { (360, 800) }
        fn present(&mut self, canvas: &Canvas) -> Result<()> {
            self.attempts += 1;
            if self.fail {
                anyhow::bail!("injected display commit failure");
            }
            self.shown.clone_from(&canvas.data);
            Ok(())
        }
        fn settle(&mut self) -> Result<()> { Ok(()) }
    }

    struct Desk {
        frames: Frames,
        app: App,
        fonts: Fonts,
        info: DeviceInfo,
        canvas: Canvas,
        panel: Panel,
    }

    impl Desk {
        fn new(start: Screen) -> Self {
            Self {
                frames: Frames::default(),
                app: App::new(start, 360, 800, 1.0),
                fonts: Fonts::load(
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts/MiSansVF.ttf"), 0,
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts/KirkMono-Regular.ttf"),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts/LexendDeca-VariableFont_wght.ttf"),
                ).unwrap(),
                info: DeviceInfo {
                    model: "desk panel".into(), codename: "desk".into(), soc: None,
                    cpu: Cpu { cores: 1, max_khz: None }, ram_kib: 0,
                    panel: Some((360, 800)), screen: None, os_version: None,
                    android: None, locale: None, time_zone: None, security_patch: None,
                    kernel: "test".into(), storage: Storage { total: 0, free: None },
                    battery: None, slot: None, snapshot: SnapshotState::None,
                    boot: Boot { unlocked: None, verified: None },
                },
                canvas: Canvas::new(360, 800),
                panel: Panel::default(),
            }
        }

        fn show(&mut self, now: u64) -> Result<bool> {
            let frame = self.frames.show(&mut self.app, true, now, |app| {
                app.compose(&mut self.canvas, &self.fonts, &self.info, "12:00", now);
                self.panel.present(&self.canvas)
            })?;
            Ok(frame == Frame::Shown)
        }
    }

    #[test]
    fn normal_frame_is_committed_once_and_idle_turn_does_no_work() {
        let mut desk = Desk::new(Screen::Home);
        assert!(desk.show(0).unwrap());
        let picture = desk.panel.shown.clone();
        assert!(!desk.show(1).unwrap());
        assert_eq!(desk.panel.attempts, 1);
        assert_eq!(desk.panel.shown, picture);
    }

    #[test]
    fn surface_that_has_gone_off_gets_a_frame_even_if_the_page_is_clean() {
        let mut desk = Desk::new(Screen::Home);
        assert!(desk.show(0).unwrap());
        let picture = desk.panel.shown.clone();
        assert_eq!(desk.frames.show(&mut desk.app, false, 1, |app| {
            app.compose(&mut desk.canvas, &desk.fonts, &desk.info, "12:00", 1);
            desk.panel.present(&desk.canvas)
        }).unwrap(), Frame::Shown);
        assert_eq!(desk.panel.attempts, 2);
        assert_eq!(desk.panel.shown, picture);
        assert!(!desk.show(2).unwrap());
    }

    #[test]
    fn persistent_commit_failure_yields_each_turn_and_keeps_input_working() {
        let mut desk = Desk::new(Screen::Decrypt);
        desk.app.data_waiting(Some((0, Keys::Digits)));
        assert!(desk.show(0).unwrap());
        let picture = desk.panel.shown.clone();
        desk.app.data_waiting(None);
        desk.panel.fail = true;

        // There is no retry inside show: the loop regains control after
        // every failure and can dispatch the next input before trying again.
        for (turn, now) in [100, 200, 300].into_iter().enumerate() {
            desk.app.tick(now);
            assert!(desk.show(now).is_err());
            assert_eq!(desk.panel.attempts, turn + 2);
            assert_eq!(desk.panel.shown, picture);
            desk.app.key(Key::Power, now);
            let effects = desk.app.key(Key::VolumeDown, now + 1);
            assert!(effects.iter().any(|effect| matches!(effect, Effect::Screenshot { .. })));
            desk.app.key_up(Key::VolumeDown, now + 2);
            desk.app.key_up(Key::Power, now + 2);
        }
        desk.panel.fail = false;
        assert!(desk.show(400).unwrap());
        assert_ne!(desk.panel.shown, picture);
    }

    #[test]
    fn retry_pacing_overrides_draw_ahead_and_reports_only_one_error_per_burst() {
        let mut desk = Desk::new(Screen::Home);
        assert!(desk.show(0).unwrap());
        desk.app.lock_now();
        desk.app.redraw();
        desk.panel.fail = true;
        assert!(desk.show(10).is_err());
        assert!(desk.frames.report_failure());

        // Even input waking poll each millisecond, a moving lock, or a
        // positive draw-ahead result cannot cause an early commit or poll(0).
        for now in 11..110 {
            desk.app.tick(now);
            let ahead = desk.app.draw_ahead(&desk.fonts, &desk.info);
            assert!(!desk.show(now).unwrap());
            assert_eq!(desk.panel.attempts, 2);
            assert_eq!(desk.frames.timeout(true, ahead, false, Some(0), now), (110 - now) as i32);
            assert!(desk.frames.timeout(true, true, false, Some(0), now) > 0);
        }
        assert!(desk.show(110).is_err());
        assert!(!desk.frames.report_failure());
        desk.panel.fail = false;
        assert!(desk.show(210).unwrap());
        desk.app.redraw();
        desk.panel.fail = true;
        assert!(desk.show(211).is_err());
        assert!(desk.frames.report_failure(), "a later failure after recovery is reported again");
    }

    #[test]
    fn failed_frame_can_sleep_past_its_retry_and_repaint_on_wake() {
        let mut desk = Desk::new(Screen::Home);
        assert!(desk.show(0).unwrap());
        desk.app.redraw();
        desk.panel.fail = true;
        assert!(desk.show(10).is_err());
        desk.app.key(Key::Power, 20);
        desk.app.key_up(Key::Power, 25);
        desk.app.tick(500);
        assert!(desk.app.panel(500).is_none());
        assert_eq!(desk.frames.timeout(false, false, false, desk.app.deadline(500), 500), 1000,
            "an expired display retry must not pace a dark panel at one millisecond");
        assert_eq!(desk.panel.attempts, 2);
        desk.app.key(Key::Power, 600);
        desk.app.key_up(Key::Power, 650);
        assert!(desk.app.panel(650).is_some());
        desk.panel.fail = false;
        assert!(desk.show(650).unwrap());
        assert_eq!(desk.panel.attempts, 3);
    }

    #[test]
    fn successful_and_idle_frames_preserve_existing_wait_rules() {
        let frames = Frames::default();
        assert_eq!(frames.timeout(true, false, false, Some(0), 500), 1);
        assert_eq!(frames.timeout(true, false, false, Some(550), 500), 50);
        assert_eq!(frames.timeout(true, false, false, None, 500), 1000);
        assert_eq!(frames.timeout(true, false, false, Some(2500), 500), 1000);
        assert_eq!(frames.timeout(true, false, true, Some(0), 500), 0);
        assert_eq!(frames.timeout(true, true, false, None, 500), 0);
    }

    #[test]
    fn completed_unlock_reaches_the_panel_after_one_failed_commit() {
        let mut desk = Desk::new(Screen::Decrypt);
        desk.app.data_waiting(Some((0, Keys::Digits)));
        assert!(desk.show(0).unwrap());
        let locked = desk.panel.shown.clone();

        // The real decrypt completion is the only source of this repaint.
        desk.app.data_waiting(None);
        desk.panel.fail = true;
        assert!(desk.show(1).is_err());
        let unlocked = desk.canvas.data.clone();
        assert_ne!(unlocked, locked, "the completed unlock changes visible pixels");
        assert_eq!(desk.panel.shown, locked, "the failed commit left the old picture visible");

        desk.panel.fail = false;
        assert_eq!(desk.frames.show(&mut desk.app, true, 2, |_| {
            panic!("a turn woken before its retry deadline must not compose or submit")
        }).unwrap(), Frame::Deferred, "the caller must distinguish deferral from an idle accepted panel");
        assert!(desk.show(101).unwrap(), "the next due turn must retry without another state change or input");
        assert_eq!(desk.panel.shown, unlocked);
        assert!(!desk.show(102).unwrap(), "a successful commit leaves the page idle");
    }
}
