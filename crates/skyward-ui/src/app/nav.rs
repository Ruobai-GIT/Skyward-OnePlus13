//! Going from page to page: one opened over another, gone back from, and
//! what each asks of the runtime as it opens.

use super::*;

/// What going back is told while work that can be stopped goes on.
const WAIT_OR_STOP: Text = texts::toast::back::WAIT_OR_STOP;

impl App {
    /// Runtime cancellation and external navigation share draft cleanup.
    pub fn browser_stopped(&mut self) {
        self.browser_clear_passwords();
        self.state.browser_field = None;
        self.refresh();
    }

    pub fn set_create_access(&mut self, path: String, access: Result<(), String>) {
        if path == self.state.files.path {
            self.state.create_access = Some((path, access));
            self.refresh();
        }
    }

    /// Open `screen` over the page shown, sliding in over it.
    pub(super) fn open(&mut self, screen: Screen) {
        self.leave(false);
        self.push(screen);
    }

    pub(super) fn push(&mut self, screen: Screen) {
        self.stack.push((screen.recovery_page(), 0.0, Focus::Unset));
        self.settle_page();
        self.refresh();
    }

    /// The page shown gives way to another, opened over it or, `back`, gone
    /// back to under it: draw it as it last showed, to slide away. Changes
    /// made before the slide's first frame keep the page that showed; a
    /// page rendered anew since it last showed gives way at once.
    pub(super) fn leave(&mut self, back: bool) {
        if self.screen() == Screen::RootModules {
            self.leave_root_modules();
        }
        if let Some(turn) = self.turn.as_mut().filter(|t| t.spring.is_none()) {
            turn.back = back;
            return;
        }
        self.end_turn();
        let Some(view) = self.shown.take() else { return };
        let mut left = self.backdrop.take().unwrap_or_else(|| Canvas::new(self.w, self.h));
        // The `<` comes up with the finger, before its page goes.
        let view = View { pressing: None, ..view };
        let t = self.theme();
        self.paint_page(&mut left, &t, None, &view);
        // A page left within the first frames of sliding in, before it was
        // drawn across, shows its colour where it was not drawn yet.
        if let Some(fr) = self.frame.as_ref().filter(|_| self.cols < self.w) {
            left.fill_rect(self.cols as f32, 0.0, (self.w - self.cols) as f32, self.h as f32, fr.bg);
        }
        self.turn = Some(Turn { back, left, spring: None });
        self.dirty = true;
    }

    /// Whether work that must not be cut short is under way: a partition
    /// being written, a package installing or flashing, a backup being
    /// restored, the filesystem or its labels made over, or Skyward going
    /// back into the recovery partitions. Going back waits for such work to
    /// end rather than leave it. The bottom home gesture waits for it too.
    ///
    /// A package counts until it has ended, whatever its stage: left as
    /// going back leaves it, the installer is told to stop, which a pull has
    /// no way to do once the page is gone.
    pub(super) fn working(&self) -> bool {
        let s = &self.state;
        let installing = !matches!(&s.install, Install::Idle | Install::Ending | Install::Finished { .. } | Install::Wiped(_));
        s.create.as_ref().is_some_and(|d| d.busy) || s.systems_work.is_some()
            || s.job.as_ref().is_some_and(|j| j.outcome.is_none())
            || s.relabel.as_ref().is_some_and(|j| j.outcome.is_none())
            || s.part_work.as_ref().is_some_and(|w| w.outcome.is_none())
            || s.backup_job.as_ref().is_some_and(|j| j.outcome.is_none())
            || s.skyward_job.as_ref().is_some_and(|j| j.outcome.is_none())
            || installing
    }

    /// Return through the same cleanup and work guards as the back key.
    /// Special roots keep control until their explicit recovery action runs.
    pub(super) fn home(&mut self, now: u64) -> Vec<Effect> {
        if self.working() || !self.stack.iter().any(|(screen, ..)| *screen == Screen::Home) {
            if self.screen() == Screen::Decrypt && self.stack.len() == 1 && !self.working() {
                return self.back(now);
            }
            return Vec::new();
        }
        let mut fx = Vec::new();
        while self.stack.len() > 1 {
            let depth = self.stack.len();
            fx.extend(self.back(now));
            if self.stack.len() == depth {
                break;
            }
        }
        // Passing the module page on the way home does not submit its scan.
        // Work already accepted by the runtime is independent of these effects.
        fx.retain(|effect| !matches!(effect, Effect::RootModules(task) if self.state.root_modules.pending.as_ref() != Some(task)));
        fx
    }

    pub(super) fn reset_recovery(&mut self) {
        if self.screen() == Screen::RootModules {
            self.leave_root_modules();
        }
        self.stack = vec![(Screen::Home, 0.0, Focus::Unset)];
        self.state.confirm = 0.0;
        self.settle_page();
        self.refresh();
    }

    /// Set the home page's search bar moving up to the search page's field,
    /// or back down, before the page changes: from where a move not yet
    /// done has it, at the speed it has.
    pub(super) fn start_morph(&mut self, into: bool, now: u64) {
        let (q, speed, title, cancel) = match self.morph.take() {
            Some(m) => {
                let (q, _) = m.at(now);
                let speed = (q - m.at(now.saturating_sub(8)).0) / 0.008;
                (q, speed, m.title, m.cancel)
            }
            None => (if into { 0.0 } else { 1.0 }, 0.0, None, None),
        };
        let target = if into { 1.0 } else { 0.0 };
        // The home page is the page shown, or the one under the search.
        let home = self.stack.len() - if into { 1 } else { 2 };
        // On the way down the keyboard goes with the search page's frame.
        let keyboard = if into { None } else { self.frame.as_ref().map(|fr| keyboard_strip(&self.theme(), fr)) };
        self.morph = Some(Morph {
            into,
            spring: Spring::new(now, (q - target) * 1000.0, speed * 1000.0, MORPH_PERIOD),
            start: now,
            scroll: self.stack[home].1,
            keyboard,
            body: None,
            title,
            cancel,
        });
        self.dirty = true;
    }

    /// Go back a page. Leaving the installing page stops what can be
    /// stopped; while a package is being read or written, the page stays.
    /// In the file manager, back climbs a folder until it reaches the root,
    /// and in a place, until it reaches the place's top.
    pub(super) fn back(&mut self, now: u64) -> Vec<Effect> {
        let (l, mut fx) = (self.state.lang, Vec::new());
        if self.stack.len() <= 1 {
            if self.screen() == Screen::Decrypt {
                self.reset_recovery();
            }
            return fx;
        }
        let morph = self.screen() == Screen::Search && self.stack[self.stack.len() - 2].0 == Screen::Home;
        if morph {
            self.start_morph(false, now);
        }
        let left = self.screen();
        match left {
            Screen::CreateEntry => {
                if self.state.create.as_ref().is_some_and(|d| d.busy) { return fx; }
                self.state.create = None;
            }
            Screen::BrowserField => self.browser_cancel_field(),
            Screen::Mount => self.state.mount_failure = None,
            // A slot picked and not switched to is put down.
            Screen::Slot => self.state.next_slot = None,
            // So is a system; the page stays while the boot partitions are
            // being written, which nothing may cut short.
            Screen::Systems => {
                if self.state.systems_work.is_some() {
                    self.say(l.pick(texts::toast::back::WRITING), now);
                    return fx;
                }
                self.state.system_pick = None;
                self.state.asking_delete = false;
            }
            Screen::Files => {
                if let Some(up) = self.state.files.up() {
                    return vec![Effect::ReadDir(up)];
                }
                // Leaving the file manager puts a picked entry down.
                self.state.clip = None;
            }
            Screen::Choose(place) => {
                if let Some(up) = self.state.folder(Screen::Choose(place)).up() {
                    return vec![Effect::ReadPlace(place, up)];
                }
            }
            Screen::FileInfo => {
                self.state.file = None;
                self.state.asking_delete = false;
            }
            // Changes not saved are given up only by going back again while
            // the warning shows.
            Screen::Editor => {
                let changed = self.state.editor.as_ref().expect("the editor page shows a file").changed;
                if changed && self.unsaved_warned.is_none_or(|at| now >= at + TOAST_MS) {
                    self.unsaved_warned = Some(now);
                    self.say(l.pick(texts::toast::back::UNSAVED), now);
                    return fx;
                }
                self.state.editor = None;
                self.unsaved_warned = None;
            }
            // Turning the choice down leaves the entry picked, for another
            // folder.
            Screen::Clash => self.state.clash = None,
            Screen::WlanPassword => {
                self.state.joining = None;
                self.state.password.clear();
            }
            Screen::WlanNetwork => self.state.details = None,
            // A list open over the page closes first.
            Screen::WlanAdd => {
                if let Some(a) = self.state.adding.as_mut().filter(|a| a.choosing) {
                    a.choosing = false;
                    self.refresh();
                    return fx;
                }
                self.state.adding = None;
                self.state.password.clear();
            }
            Screen::FileJob => {
                if self.state.job.as_ref().is_some_and(|j| j.outcome.is_none()) {
                    self.say(l.pick(WAIT_OR_STOP), now);
                    return fx;
                }
                self.state.job = None;
            }
            Screen::Relabel => {
                if self.state.relabel.as_ref().is_some_and(|j| j.outcome.is_none()) {
                    self.say(l.pick(WAIT_OR_STOP), now);
                    return fx;
                }
                self.state.relabel = None;
            }
            // Work on a partition cannot be stopped halfway. Done, the
            // partition may hold another filesystem, and what is to be done
            // to it is chosen afresh.
            Screen::PartWork => {
                if self.state.part_work.as_ref().is_some_and(|w| w.outcome.is_none()) {
                    self.say(l.pick(texts::toast::back::WAIT), now);
                    return fx;
                }
                self.state.part_work = None;
                self.state.fs_action = FsAction::Repair;
            }
            Screen::RestoreBackup => {
                self.state.restore = None;
                self.state.asking_delete = false;
            }
            // The page stays while Skyward is updated: once downloaded, the
            // build is written at once, which nothing may cut short.
            Screen::SkywardUpdate => match self.state.skyward_job.as_ref().filter(|j| j.outcome.is_none()).map(|j| j.stage) {
                Some(Some(SkywardStage::Write { .. })) => {
                    self.say(l.pick(texts::toast::back::WRITING), now);
                    return fx;
                }
                Some(_) => {
                    self.say(l.pick(WAIT_OR_STOP), now);
                    return fx;
                }
                None => {}
            },
            // A restore that has begun writing cannot be stopped.
            Screen::BackupJob => {
                let job = self.state.backup_job.as_ref().expect("the backup page shows work");
                if job.outcome.is_none() {
                    let writing = job.restore && job.at.is_some_and(|a| !a.checking);
                    let said = if writing { texts::toast::back::RESTORING } else { WAIT_OR_STOP };
                    self.say(l.pick(said), now);
                    return fx;
                }
                self.state.backup_job = None;
            }
            _ => {}
        }
        if self.screen() == Screen::Installing {
            match self.state.install {
                // Initial identification and signature checking only read the
                // package. Back cancels either before an install can be agreed to.
                Install::Checking { stage: None | Some(Stage::Signature { .. }), .. } => {
                    self.state.install = Install::Ending;
                    fx.push(Effect::Cancel);
                }
                Install::Checking { .. } => {
                    self.say(l.pick(texts::toast::back::READING), now);
                    return fx;
                }
                Install::Updating { .. } | Install::Scripting { .. } => {
                    self.say(l.pick(texts::toast::back::INSTALLING), now);
                    return fx;
                }
                Install::Flashing { .. } => {
                    self.say(l.pick(texts::toast::back::FLASHING), now);
                    return fx;
                }
                Install::Systeming { .. } => {
                    self.say(l.pick(texts::toast::back::INSTALLING), now);
                    return fx;
                }
                Install::Opening => {
                    self.say(l.pick(DATA_OPENING), now);
                    return fx;
                }
                Install::Wiping => {
                    self.say(l.pick(texts::toast::back::WIPING), now);
                    return fx;
                }
                Install::Starting
                | Install::Locked(_)
                | Install::Waiting
                | Install::Choosing(_)
                | Install::SystemChoosing(_)
                | Install::Confirming { .. }
                | Install::ConfirmingScript => {
                    self.state.install = Install::Ending;
                    fx.push(Effect::Cancel);
                }
                // Rescue waits on for the computer's next command until
                // its page is left.
                Install::Finished { .. } | Install::Wiped(_) if self.state.source == Source::Rescue => {
                    self.state.install = Install::Ending;
                    fx.push(Effect::Cancel);
                }
                Install::Finished { .. } | Install::Wiped(_) => self.state.install = Install::Idle,
                Install::Idle | Install::Ending => {}
            }
        }
        if !morph {
            self.leave(true);
        }
        self.stack.pop();
        if left.browser_family() && !self.screen().browser_family() {
            self.browser_stopped();
            fx.push(Effect::Browser(skyward_net::browser::Command::Stop));
        }
        self.state.confirm = 0.0;
        self.settle_page();
        self.refresh();
        // Coming back to the list of backups looks for them again: one may
        // have been made, deleted or opened up to be read since. So does
        // coming back to the partitions after work on one, which may have
        // changed what it holds.
        match self.screen() {
            Screen::Restore => fx.push(self.find_backups()),
            Screen::RootModules => fx.extend(self.enter_root_modules()),
            Screen::Filesystem | Screen::Filesystems if left == Screen::PartWork => fx.push(Effect::ReadFilesystems),
            _ => {}
        }
        fx
    }

    /// What the page shown first asks of the runtime as it shows.
    pub fn arrive(&mut self) -> Vec<Effect> {
        self.arrive_at(self.screen())
    }

    /// What a page asks of the runtime as it opens: what it shows read, or
    /// started. The decrypt page opens the data partition, which is also
    /// how it learns which control a user's screen lock is answered with.
    pub(super) fn arrive_at(&mut self, s: Screen) -> Vec<Effect> {
        match s {
            Screen::RootModules => self.enter_root_modules(),
            Screen::Mount => vec![Effect::ReadMounts],
            Screen::Filesystems => vec![Effect::ReadFilesystems],
            Screen::Slot | Screen::Reboot => vec![Effect::ReadSlots],
            Screen::Systems => vec![Effect::ReadSystems],
            Screen::Restore => vec![self.find_backups()],
            Screen::Files => vec![Effect::ReadDir(self.state.files.path.clone())],
            Screen::Choose(place) if self.state.place_open(place) => vec![Effect::ReadPlace(place, self.state.folder(s).path.clone())],
            Screen::Search => {
                self.state.search.clear();
                self.state.layer = Layer::Letters;
                Vec::new()
            }
            Screen::Terminal => {
                self.state.layer = Layer::Letters;
                if self.term.is_none() {
                    self.shell_folder = "/".into();
                    vec![Effect::StartShell(self.shell_folder.clone())]
                } else {
                    Vec::new()
                }
            }
            Screen::Decrypt if matches!(self.state.data, Data::Closed | Data::Failed(_)) => self.open_data(),
            // As the stock updater does, the page asks the update server as
            // it opens, once a network is joined and nothing has been heard.
            Screen::Update => {
                let mut fx = vec![Effect::ReadUpdate];
                if self.state.update_server && matches!(self.state.check, Check::Idle | Check::Failed(_)) && self.state.online() {
                    self.state.check = Check::Asking;
                    fx.push(Effect::CheckUpdate);
                }
                fx
            }
            // Skyward's own page asks GitHub the same way.
            Screen::SkywardUpdate if matches!(self.state.skyward_check, SkywardCheck::Idle | SkywardCheck::Failed(_)) && self.state.online() => {
                self.state.skyward_check = SkywardCheck::Asking;
                vec![Effect::CheckSkyward]
            }
            Screen::Wlan if self.state.wlan.as_ref().is_some_and(|w| w.power == Power::On) => vec![Effect::ScanWlan],
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::testing::*;

    #[test]
    fn recovery_navigation_bottom_gestures_act_on_the_recovery_stack() {
        let (f, i) = (fonts(), info());
        let mut app = opened(Screen::Settings, &f, &i);
        let bottom = H as f32 - 1.0;
        let x = W as f32 / 2.0;
        // A quick but short pull, then the old pull-and-hold gesture.
        for (distance, elapsed, held) in [(15.0, 12, 0), (100.0, 150, 500)] {
            app.touch(Touch::Down(x, bottom), &f, 1000);
            app.touch(Touch::Move(x, bottom - PPD * distance), &f, 1000 + elapsed);
            app.touch(Touch::Up, &f, 1000 + elapsed + held);
            app.tick(3000);
            assert_eq!(app.screen(), Screen::Settings);
        }
        // If a tasks layer intercepted touches, this real Settings row would
        // close that layer instead of opening its page.
        tap_at(&mut app, &f, &i, Action::Open(Screen::ScreenOff), 4000);
        assert_eq!(app.screen(), Screen::ScreenOff);
        bottom_home(&mut app, &f, &i, 5000);
        assert_recovery_home(&mut app, &f, &i);
        assert!(press(&mut app, Key::Back, 7500).is_empty());
        assert_recovery_home(&mut app, &f, &i);
        bottom_home(&mut app, &f, &i, 8000);
        assert_recovery_home(&mut app, &f, &i);
    }

    #[test]
    fn recovery_navigation_bottom_home_waits_for_work_and_preserves_the_installer_report() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, W, H, PPD);
        app.start_sideload();
        app.install(skyward_install::Event::Installing { version: None }, 0);
        bottom_home(&mut app, &f, &i, 1000);
        assert_eq!(app.screen(), Screen::Installing);
        assert!(matches!(app.state.install, Install::Updating { .. }));
        assert!(press(&mut app, Key::Back, 4000).is_empty());
        assert_eq!(app.screen(), Screen::Installing);
        app.install(skyward_install::Event::Finished(skyward_install::Outcome::Cancelled), 5000);
        bottom_home(&mut app, &f, &i, 6000);
        assert_recovery_home(&mut app, &f, &i);
    }

    #[test]
    fn recovery_navigation_bottom_home_does_not_leave_special_roots() {
        let (f, i) = (fonts(), info());
        let mut fastboot = App::new(Screen::Fastboot, W, H, PPD);
        bottom_home(&mut fastboot, &f, &i, 1000);
        assert!(fastboot.frame(&f, &i).hits.iter().any(|h| h.action == Action::EnterRecovery));
        let mut wipe = App::new(Screen::Home, W, H, PPD);
        wipe.erase_started(true, true, vec![Part::Data, Part::Metadata]);
        bottom_home(&mut wipe, &f, &i, 1000);
        assert!(wipe.frame(&f, &i).hits.is_empty(), "BCB wipe still owns the panel while it is erasing");
        wipe.erase_ended(Err(EraseStop::Failed(Part::Metadata, "test report".into())), 4000);
        bottom_home(&mut wipe, &f, &i, 5000);
        assert_eq!(tap_at(&mut wipe, &f, &i, Action::Dismiss, 8000), vec![Effect::Dismiss]);
        assert_recovery_home(&mut wipe, &f, &i);
    }

    #[test]
    fn normal_start_exposes_recovery_controls_on_the_first_frame() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Desktop, W, H, PPD);
        let frame = app.frame(&f, &i);
        assert_eq!(frame.title, pages::HOME_TITLE);
        assert!(frame.hits.iter().any(|hit| hit.action == Action::Open(Screen::Install)));
        assert!(frame.hits.iter().any(|hit| hit.action == Action::Open(Screen::Mount)));
        assert!(frame.hits.iter().all(|hit| !matches!(hit.action, Action::Open(Screen::Calculator | Screen::Clock))));
        assert_eq!(tap(&mut app, &f, &i, Action::Open(Screen::Install)), Vec::<Effect>::new());
        assert_eq!(app.screen(), Screen::Install);
        assert!(press(&mut app, Key::Back, 0).is_empty());
        assert_eq!(app.screen(), Screen::Home);
    }

    #[test]
    fn recovery_navigation_selector_and_legacy_requests_render_recovery_controls() {
        let (f, i) = (fonts(), info());
        assert_eq!(recovery_start(false), Screen::Decrypt);
        assert_eq!(recovery_start(true), Screen::Decrypt);
        let mut app = App::new(recovery_start(false), W, H, PPD);
        assert_eq!(app.arrive(), vec![Effect::OpenData]);
        app.data_waiting(None);
        assert_recovery_home(&mut app, &f, &i);
        tap(&mut app, &f, &i, Action::Open(Screen::Settings));
        assert!(app.act(Action::Open(Screen::Desktop), 1000).is_empty());
        assert_recovery_home(&mut app, &f, &i);
        assert!(press(&mut app, Key::Back, 2000).is_empty());
        assert_recovery_home(&mut app, &f, &i);
        assert!(app.stack.iter().all(|(screen, ..)| *screen != Screen::Desktop));
        let t = app.theme();
        let cx = Ctx { t: &t, f: &f, info: &i, state: &app.state, term: None, band: None, now: 0, wallpaper: None };
        let frame = pages::render(Screen::Desktop, &cx);
        assert_eq!(frame.title, pages::HOME_TITLE);
        assert!(frame.hits.iter().any(|hit| hit.action == Action::Open(Screen::Install)));
        let mut unlock = App::new(recovery_start(true), W, H, PPD);
        assert_eq!(unlock.arrive(), vec![Effect::OpenData]);
        assert!(unlock.frame(&f, &i).hits.iter().any(|hit| hit.action == Action::Skip));
    }

    #[test]
    fn rows_open_pages_and_back_returns() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, W, H, PPD);
        tap(&mut app, &f, &i, Action::Open(Screen::Settings));
        assert_eq!(app.screen(), Screen::Settings);
        tap_back(&mut app, &f, &i, 0);
        assert_eq!(app.screen(), Screen::Home);
        app.key(Key::Back, 0);
        assert_eq!(app.screen(), Screen::Home, "back on the first page stays there");
    }

    #[test]
    fn the_back_control_stays_put_while_the_page_scrolls() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, W, H, PPD);
        tap(&mut app, &f, &i, Action::Open(Screen::Settings));
        app.frame(&f, &i);
        app.touch(Touch::Down(700.0, 2400.0), &f, 0);
        app.touch(Touch::Move(700.0, 2200.0), &f, 0);
        app.touch(Touch::Move(700.0, 2100.0), &f, 0);
        app.touch(Touch::Up, &f, 0);
        assert_eq!(app.top().1, 300.0);
        tap_back(&mut app, &f, &i, 0);
        assert_eq!(app.screen(), Screen::Home);
    }

    #[test]
    fn a_page_opened_slides_in_over_the_page_it_opens_from_and_back_off_it() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, W, H, PPD);
        let mut c = Canvas::new(W, H);
        app.compose(&mut c, &f, &i, "12:00", 0);
        let home = shot(&c);
        tap_at(&mut app, &f, &i, Action::Open(Screen::Mount), 1000);
        assert_eq!(app.screen(), Screen::Mount);
        assert_eq!(app.deadline(1000), Some(0), "it slides frame by frame");
        // The slide sets off with its first frame, the page opened still
        // past the right edge.
        app.compose(&mut c, &f, &i, "12:00", 1000);
        let first = shot(&c);
        app.compose(&mut c, &f, &i, "12:00", 1050);
        let mid = shot(&c);
        app.compose(&mut c, &f, &i, "12:00", 3000);
        assert!(app.turn.is_none(), "come to rest, the page left is let go");
        assert_ne!(app.deadline(3000), Some(0));
        let mount = shot(&c);
        for y in [H / 3, H / 2, H - 200] {
            check_slide(&first, &mount, &home, y, (W, 0, 256));
            check_slide(&mid, &mount, &home, y, slid(false, 50));
        }
        let (front, _, _) = slid(false, 50);
        assert!((front as f32 / W as f32 - 0.728).abs() < 0.01, "about three quarters of the way in after 50 ms: {front}");

        tap_back(&mut app, &f, &i, 4000);
        assert_eq!(app.screen(), Screen::Home);
        app.compose(&mut c, &f, &i, "12:00", 4000);
        let first = shot(&c);
        app.compose(&mut c, &f, &i, "12:00", 4060);
        let mid = shot(&c);
        app.compose(&mut c, &f, &i, "12:00", 6000);
        assert!(app.turn.is_none());
        let home = shot(&c);
        for y in [H / 3, H / 2, H - 200] {
            check_slide(&first, &mount, &home, y, (0, W / 4, ((1.0 - BEHIND_DIM) * 256.0).round() as u32));
            check_slide(&mid, &mount, &home, y, slid(true, 60));
        }
    }

    #[test]
    fn a_page_sliding_has_its_leading_corners_rounded_as_the_screens_are() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, W, H, PPD);
        app.set_screen_corners(140.0);
        let mut c = Canvas::new(W, H);
        app.compose(&mut c, &f, &i, "12:00", 0);
        let home = shot(&c);
        tap_at(&mut app, &f, &i, Action::Open(Screen::Mount), 1000);
        app.compose(&mut c, &f, &i, "12:00", 1000);
        app.compose(&mut c, &f, &i, "12:00", 1050);
        let mid = shot(&c);
        app.compose(&mut c, &f, &i, "12:00", 3000);
        let mount = shot(&c);
        let (front, behind, keep) = slid(false, 50);
        let at = |c: &Canvas, x: u32, y: u32| c.data[((y * W + x) * 4) as usize] as u32;
        let y = H - 3;
        assert_eq!(at(&mid, front + 5, y), (at(&home, front + 5 + behind, y) * keep) >> 8, "the corner's tip shows the page behind");
        assert_eq!(at(&mid, front + 140, y), at(&mount, 140, y), "past the corner's curve the page in front is whole");
        assert_eq!(at(&mid, front + 5, H / 2), at(&mount, 5, H / 2), "between the corners its edge is straight");
    }

    #[test]
    fn a_finger_brings_a_sliding_page_to_rest_and_a_page_never_shown_gives_way_at_once() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, W, H, PPD);
        let mut c = Canvas::new(W, H);
        app.compose(&mut c, &f, &i, "12:00", 0);
        tap_at(&mut app, &f, &i, Action::Open(Screen::Mount), 1000);
        app.compose(&mut c, &f, &i, "12:00", 1000);
        app.touch(Touch::Down(W as f32 / 2.0, H as f32 / 2.0), &f, 1030);
        assert!(app.turn.is_none(), "a finger brings it to rest");
        app.touch(Touch::Up, &f, 1060);

        // A page rendered anew since it last showed is not drawn as it
        // stands: what replaces it shows at once.
        app.refresh();
        tap_back(&mut app, &f, &i, 2000);
        assert_eq!(app.screen(), Screen::Home);
        assert!(app.turn.is_none());
    }

    #[test]
    fn every_unfinished_entry_now_opens_its_page() {
        let (f, i) = (fonts(), DeviceInfo { slot: Some(Slot::B), ..info() });
        let routes: [(Screen, Screen); 13] = [
            (Screen::Home, Screen::Search),
            (Screen::Home, Screen::Backup),
            (Screen::Home, Screen::Restore),
            (Screen::Home, Screen::Advanced),
            (Screen::Advanced, Screen::Files),
            (Screen::Advanced, Screen::Terminal),
            (Screen::Advanced, Screen::Logs),
            (Screen::Settings, Screen::Language),
            (Screen::Settings, Screen::TimeZone),
            (Screen::Settings, Screen::Terminal),
            (Screen::About, Screen::Logs),
            (Screen::Specs, Screen::License),
            (Screen::Specs, Screen::FontLicense),
        ];
        for (from, to) in routes {
            let mut app = App::new(from, W, H, PPD);
            tap(&mut app, &f, &i, Action::Open(to));
            assert_eq!(app.screen(), to, "from {from:?}");
        }
        let mut app = App::new(Screen::Reboot, W, H, PPD);
        tap(&mut app, &f, &i, Action::Open(Screen::Slot));
        assert_eq!(app.screen(), Screen::Slot);
    }
}
