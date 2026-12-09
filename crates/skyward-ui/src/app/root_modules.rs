//! Root module work requested by the page and reported by the runtime.

use super::*;
use skyward_root_modules::{Error, Module, ModuleKey, Snapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootRequestId { pub epoch: u64, pub sequence: u64 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootRow { pub snapshot: RootRequestId, pub index: usize }
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootOperation {
    Scan,
    SetEnabled { key: ModuleKey, enabled: bool },
    MarkRemove { key: ModuleKey },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootTask { pub id: RootRequestId, pub operation: RootOperation }
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootAccess {
    Mounted { read_only: bool, ce_unlocked: bool },
    Unmounted,
    Unknown(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootUnavailable { DataUnmounted, DirectoryMissing, PermissionDenied, KeyUnavailable, MountUnknown }
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootFailure { Unavailable(RootUnavailable), Backend(Error), Worker(String) }
// Keep the frozen by-value worker/report protocol; only one UI task is pending.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootOutcome { Scanned(Snapshot), Changed(Module) }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootReport { pub task: RootTask, pub access: RootAccess, pub result: Result<RootOutcome, RootFailure> }
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootView { Idle, Loading, Ready, Unavailable(RootUnavailable), Failed(RootFailure) }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootModulesState {
    pub epoch: u64,
    pub next_sequence: u64,
    pub snapshot_id: Option<RootRequestId>,
    pub snapshot: Option<Snapshot>,
    pub view: RootView,
    pub access: Option<RootAccess>,
    pub pending: Option<RootTask>,
    pub remove: Option<RootRow>,
    pub notice: Option<String>,
}
impl Default for RootModulesState {
    fn default() -> Self {
        Self { epoch: 0, next_sequence: 1, snapshot_id: None, snapshot: None,
            view: RootView::Idle, access: None, pending: None, remove: None, notice: None }
    }
}

impl RootModulesState {
    pub(crate) fn start_change(&mut self, row: RootRow, op: RootOperation) -> Result<RootTask, ()> {
        self.actionable(row).ok_or(())?;
        let sequence = self.next_sequence.checked_add(1).ok_or(())?;
        let task = RootTask { id: RootRequestId { epoch: self.epoch, sequence: self.next_sequence }, operation: op };
        self.next_sequence = sequence;
        self.pending = Some(task.clone());
        self.view = RootView::Loading;
        self.notice = None;
        Ok(task)
    }

    pub(crate) fn begin_remove(&mut self, row: RootRow) -> bool {
        if self.actionable(row).is_none() { return false; }
        self.remove = if self.remove == Some(row) { None } else { Some(row) };
        true
    }

    /// The exact same gate is used while drawing and when a touch is released.
    pub(crate) fn actionable(&self, row: RootRow) -> Option<&Module> {
        if self.view != RootView::Ready || self.pending.is_some() || self.snapshot_id != Some(row.snapshot)
            || !matches!(self.access, Some(RootAccess::Mounted { read_only: false, .. })) { return None; }
        let snapshot = self.snapshot.as_ref().filter(|s| !s.read_only)?;
        snapshot.modules.get(row.index).filter(|m| !m.flags.pending_remove && m.capability == skyward_root_modules::Capability::CommonMarkers)
    }
}

impl App {
    /// Adopt only the readback for this page's complete, currently pending task.
    pub fn report_root_modules(&mut self, report: RootReport, _now: u64) {
        if self.screen() != Screen::RootModules { return; }
        let root = &mut self.state.root_modules;
        if report.task.id.epoch != root.epoch || root.pending.as_ref() != Some(&report.task) { return; }
        match (&report.task.operation, &report.result) {
            (RootOperation::Scan, Ok(RootOutcome::Scanned(_))) => {}
            (RootOperation::SetEnabled { key, .. } | RootOperation::MarkRemove { key }, Ok(RootOutcome::Changed(module)))
                if &module.key == key && root.snapshot.as_ref().is_some_and(|s| s.modules.iter().any(|m| &m.key == key)) => {}
            (_, Err(_)) => {}
            _ => return,
        }
        root.access = Some(report.access);
        root.pending = None;
        root.remove = None;
        root.notice = None;
        match report.result {
            Ok(RootOutcome::Scanned(mut snapshot)) => {
                snapshot.read_only |= matches!(root.access, Some(RootAccess::Mounted { read_only: true, .. }));
                root.snapshot = Some(snapshot);
                root.snapshot_id = Some(report.task.id);
                root.view = RootView::Ready;
            }
            Ok(RootOutcome::Changed(module)) => {
                let snapshot = root.snapshot.as_mut().expect("validated snapshot");
                let current = snapshot.modules.iter_mut().find(|m| m.key == module.key).expect("validated key");
                *current = module;
                snapshot.read_only |= matches!(root.access, Some(RootAccess::Mounted { read_only: true, .. }));
                root.snapshot_id = Some(report.task.id);
                root.view = RootView::Ready;
            }
            Err(RootFailure::Unavailable(why)) => root.view = RootView::Unavailable(why),
            Err(error) => root.view = RootView::Failed(error),
        }
        self.state.confirm = 0.0;
        self.drag = Drag::Idle;
        self.refresh();
    }

    pub(super) fn start_root_change(&mut self, row: RootRow, operation: RootOperation) -> Vec<Effect> {
        if self.screen() != Screen::RootModules { return Vec::new(); }
        if self.state.root_modules.actionable(row).is_some()
            && self.state.root_modules.next_sequence.checked_add(1).is_none() {
            return self.root_counter_exhausted();
        }
        let task = match self.state.root_modules.start_change(row, operation) {
            Ok(task) => task,
            Err(()) => return Vec::new(),
        };
        self.state.root_modules.remove = None;
        self.state.confirm = 0.0;
        self.refresh();
        vec![Effect::RootModules(task)]
    }

    pub(super) fn leave_root_modules(&mut self) {
        let root = &mut self.state.root_modules;
        root.pending = None;
        root.remove = None;
        root.notice = None;
        self.state.confirm = 0.0;
        if let Some(epoch) = root.epoch.checked_add(1) {
            root.epoch = epoch;
            root.view = RootView::Idle;
        } else {
            self.root_counter_exhausted();
        }
    }

    pub(super) fn enter_root_modules(&mut self) -> Vec<Effect> {
        if self.state.root_modules.pending.is_some() { return Vec::new(); }
        let Some(epoch) = self.state.root_modules.epoch.checked_add(1) else {
            return self.root_counter_exhausted();
        };
        self.state.root_modules.epoch = epoch;
        self.scan_root_modules()
    }

    pub(super) fn scan_root_modules(&mut self) -> Vec<Effect> {
        if self.screen() != Screen::RootModules || self.state.root_modules.pending.is_some() { return Vec::new(); }
        let root = &mut self.state.root_modules;
        let Some(next) = root.next_sequence.checked_add(1) else { return self.root_counter_exhausted(); };
        let task = RootTask { id: RootRequestId { epoch: root.epoch, sequence: root.next_sequence }, operation: RootOperation::Scan };
        root.next_sequence = next;
        root.pending = Some(task.clone());
        root.remove = None;
        root.notice = None;
        root.view = RootView::Loading;
        self.state.confirm = 0.0;
        self.refresh();
        vec![Effect::RootModules(task)]
    }

    fn root_counter_exhausted(&mut self) -> Vec<Effect> {
        let root = &mut self.state.root_modules;
        // Exhaustion is terminal for this App, including after refresh/re-entry.
        // Reserving the last sequence seals the remaining space without reuse.
        root.next_sequence = u64::MAX;
        root.pending = None;
        root.remove = None;
        root.view = RootView::Failed(RootFailure::Worker(self.state.lang.pick([
            "请求计数已用尽，请重新启动 Recovery", "要求計數已用盡，請重新啟動 Recovery", "Request counter exhausted. Restart Recovery",
        ]).into()));
        self.state.confirm = 0.0;
        self.refresh();
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use crate::app::{testing::*, *};
    use skyward_root_modules::RootModules;

    fn store(names: &[&str]) -> (tempfile::TempDir, RootModules) {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("module.prop"), format!("id=display-{name}\nname=Module {name}\nversion=v1.2\nauthor=Skyward\ndescription=A module for the UI fixture\n")).unwrap();
        }
        let store = RootModules::at(dir.path());
        (dir, store)
    }

    fn task(fx: Vec<Effect>) -> RootTask {
        let [Effect::RootModules(task)] = fx.as_slice() else { panic!("one Root task: {fx:?}") };
        task.clone()
    }

    fn scan_report(task: RootTask, store: &RootModules) -> RootReport {
        RootReport { task, access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Ok(RootOutcome::Scanned(store.scan().unwrap())) }
    }

    fn ready(store: &RootModules, f: &Fonts, i: &DeviceInfo) -> App {
        let mut app = opened(Screen::RootModules, f, i);
        let scan = app.state.root_modules.pending.clone().unwrap();
        app.report_root_modules(scan_report(scan, store), 1);
        app
    }

    fn row(app: &App, index: usize) -> RootRow {
        RootRow { snapshot: app.state.root_modules.snapshot_id.unwrap(), index }
    }

    fn mutable_hits(app: &mut App, f: &Fonts, i: &DeviceInfo) -> usize {
        app.frame(f, i).hits.iter().filter(|hit| matches!(hit.action,
            Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_) | Action::Confirm(Confirm::RootModuleRemove))).count()
    }

    fn capture(app: &mut App, f: &Fonts, i: &DeviceInfo, name: &str) {
        if let Some(directory) = std::env::var_os("SKYWARD_ROOT_UI_SHOTS") {
            let directory = std::path::PathBuf::from(directory);
            std::fs::create_dir_all(&directory).unwrap();
            let mut canvas = Canvas::new(W, H);
            app.compose(&mut canvas, f, i, "21:30", 10_000);
            canvas.write_png(std::fs::File::create(directory.join(format!("{name}.png"))).unwrap()).unwrap();
        }
    }

    #[test]
    fn search_keyboard_opens_the_same_background_scan_page() {
        let (f, i) = (fonts(), info());
        let mut app = opened(Screen::Search, &f, &i);
        type_text(&mut app, &f, &i, "root");
        let scan = task(tap(&mut app, &f, &i, Action::Open(Screen::RootModules)));
        assert_eq!(scan.operation, RootOperation::Scan);
        assert_eq!(app.screen(), Screen::RootModules);
        assert_eq!(mutable_hits(&mut app, &f, &i), 0);
    }

    #[test]
    fn malformed_or_mismatched_reports_cannot_clear_the_pending_task() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one", "two"]);
        let mut app = opened(Screen::RootModules, &f, &i);
        let scan = app.state.root_modules.pending.clone().unwrap();
        let snapshot = store.scan().unwrap();
        let expected = app.state.root_modules.clone();
        for change in 0..4 {
            let mut report = scan_report(scan.clone(), &store);
            match change {
                0 => report.task.id.epoch += 1,
                1 => report.task.id.sequence += 1,
                2 => report.task.operation = RootOperation::MarkRemove { key: snapshot.modules[0].key.clone() },
                _ => report.result = Ok(RootOutcome::Changed(snapshot.modules[0].clone())),
            }
            app.report_root_modules(report, 2);
            assert_eq!(app.state.root_modules, expected);
        }
        app.report_root_modules(scan_report(scan, &store), 3);
        let first = row(&app, 0);
        let operation = task(tap_at(&mut app, &f, &i, Action::RootModuleEnabled { row: first, enabled: false }, 4));
        let pending = app.state.root_modules.clone();
        for outcome in [RootOutcome::Scanned(snapshot.clone()), RootOutcome::Changed(snapshot.modules[1].clone())] {
            app.report_root_modules(RootReport { task: operation.clone(), access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Ok(outcome) }, 5);
            assert_eq!(app.state.root_modules, pending);
        }
        let key = match &operation.operation { RootOperation::SetEnabled { key, .. } => key, _ => unreachable!() };
        let report = RootReport { task: operation.clone(), access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Ok(RootOutcome::Changed(store.set_enabled(key, false).unwrap())) };
        app.report_root_modules(report.clone(), 6);
        assert!(!app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags.enabled);
        assert_eq!(app.state.root_modules.snapshot_id, Some(operation.id));
        let accepted = app.state.root_modules.clone();
        app.report_root_modules(report, 7);
        assert_eq!(app.state.root_modules, accepted);
    }

    #[test]
    fn refreshed_reordered_rows_reject_all_old_card_actions() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one", "two"]);
        let mut app = ready(&store, &f, &i);
        let old = row(&app, 0);
        tap_at(&mut app, &f, &i, Action::RootModuleRemove(old), 2);
        let scan = task(tap_at(&mut app, &f, &i, Action::RefreshRootModules, 3));
        assert!(app.state.root_modules.remove.is_none());
        let mut report = scan_report(scan, &store);
        if let Ok(RootOutcome::Scanned(snapshot)) = &mut report.result { snapshot.modules.reverse(); }
        app.report_root_modules(report, 4);
        let fresh = row(&app, 0);
        assert_ne!(old.snapshot, fresh.snapshot);
        let before = app.state.root_modules.clone();
        assert!(app.act(Action::RootModuleEnabled { row: old, enabled: false }, 5).is_empty());
        assert!(app.act(Action::RootModuleRemove(old), 5).is_empty());
        assert!(app.confirmed(Confirm::RootModuleRemove, 5).is_empty());
        assert_eq!(app.state.root_modules, before);
        let change = task(tap_at(&mut app, &f, &i, Action::RootModuleEnabled { row: fresh, enabled: false }, 6));
        let RootOperation::SetEnabled { key, .. } = change.operation else { unreachable!() };
        assert_eq!(key.directory(), "two");
    }

    #[test]
    fn readonly_evidence_and_cached_or_removed_modules_have_no_write_hits() {
        let (f, i) = (fonts(), info());
        let (dir, store) = store(&["normal", "cached-init", "cached-pre", "pending", "disabled"]);
        for (name, marker) in [("cached-init", "initrc"), ("cached-pre", "preinit"), ("pending", "remove"), ("disabled", "disable")] {
            std::fs::write(dir.path().join(name).join(marker), b"").unwrap();
        }
        let mut app = ready(&store, &f, &i);
        let snapshot = app.state.root_modules.snapshot.as_ref().unwrap();
        let entries: Vec<_> = snapshot.modules.iter().enumerate().map(|(index, module)| (index, module.key.directory().to_owned())).collect();
        assert_eq!(mutable_hits(&mut app, &f, &i), 4, "only normal and disabled cards can change");
        for (index, name) in entries {
            if name == "normal" || name == "disabled" { continue; }
            let guarded = row(&app, index);
            assert!(app.act(Action::RootModuleEnabled { row: guarded, enabled: false }, 2).is_empty());
            assert!(app.act(Action::RootModuleRemove(guarded), 2).is_empty());
            assert!(app.state.root_modules.remove.is_none());
        }
        capture(&mut app, &f, &i, "root-cached-and-markers");
        for snapshot_read_only in [false, true] {
            let mut app = opened(Screen::RootModules, &f, &i);
            let scan = app.state.root_modules.pending.clone().unwrap();
            let mut report = scan_report(scan, &store);
            report.access = RootAccess::Mounted { read_only: !snapshot_read_only, ce_unlocked: false };
            if let Ok(RootOutcome::Scanned(snapshot)) = &mut report.result { snapshot.read_only = snapshot_read_only; }
            app.report_root_modules(report, 3);
            assert!(app.state.root_modules.snapshot.as_ref().unwrap().read_only);
            assert_eq!(mutable_hits(&mut app, &f, &i), 0);
            let guarded = row(&app, 0);
            assert!(app.act(Action::RootModuleEnabled { row: guarded, enabled: false }, 4).is_empty());
            assert!(app.act(Action::RootModuleRemove(guarded), 4).is_empty());
        }
        assert!(!dir.path().join("normal/disable").exists());
        assert!(!dir.path().join("normal/remove").exists());
    }

    #[test]
    fn leaving_during_a_write_keeps_the_worker_result_out_of_the_next_visit() {
        let (f, i) = (fonts(), info());
        let (dir, store) = store(&["one"]);
        let mut app = ready(&store, &f, &i);
        let first = row(&app, 0);
        let change = task(tap_at(&mut app, &f, &i, Action::RootModuleEnabled { row: first, enabled: false }, 2));
        let busy = app.state.root_modules.clone();
        assert!(app.act(Action::RootModuleEnabled { row: first, enabled: false }, 3).is_empty());
        assert!(app.act(Action::RootModuleRemove(first), 3).is_empty());
        assert!(app.act(Action::RefreshRootModules, 3).is_empty());
        assert_eq!(app.state.root_modules, busy);
        assert!(app.key(Key::Back, 4).is_empty(), "ordinary navigation does not cancel background writes");
        assert_recovery_home(&mut app, &f, &i);
        let RootOperation::SetEnabled { key, .. } = &change.operation else { unreachable!() };
        let readback = store.set_enabled(key, false).unwrap();
        assert!(dir.path().join("one/disable").exists());
        let scan = task(tap_at(&mut app, &f, &i, Action::Open(Screen::RootModules), 5));
        let waiting = app.state.root_modules.clone();
        app.report_root_modules(RootReport { task: change, access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Ok(RootOutcome::Changed(readback)) }, 6);
        assert_eq!(app.state.root_modules, waiting);
        app.report_root_modules(scan_report(scan, &store), 7);
        assert!(!app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags.enabled);
    }

    #[test]
    fn loading_empty_issues_and_unavailable_reports_remain_distinct() {
        let (f, i) = (fonts(), info());
        let (dir, store) = store(&[]);
        let mut app = opened(Screen::RootModules, &f, &i);
        assert_eq!(app.state.root_modules.view, RootView::Loading);
        assert_eq!(mutable_hits(&mut app, &f, &i), 0);
        let scan = app.state.root_modules.pending.clone().unwrap();
        app.report_root_modules(scan_report(scan, &store), 1);
        assert_eq!(app.state.root_modules.view, RootView::Ready);
        assert!(app.state.root_modules.snapshot.as_ref().unwrap().modules.is_empty());
        assert!(app.state.root_modules.snapshot.as_ref().unwrap().issues.is_empty());
        capture(&mut app, &f, &i, "root-empty");
        std::fs::create_dir(dir.path().join("bad name")).unwrap();
        let scan = task(tap_at(&mut app, &f, &i, Action::RefreshRootModules, 2));
        app.report_root_modules(scan_report(scan, &store), 3);
        let snapshot = app.state.root_modules.snapshot.as_ref().unwrap();
        assert!(snapshot.modules.is_empty());
        assert!(!snapshot.issues.is_empty());
        capture(&mut app, &f, &i, "root-issues");
        for why in [RootUnavailable::DataUnmounted, RootUnavailable::DirectoryMissing, RootUnavailable::PermissionDenied, RootUnavailable::KeyUnavailable, RootUnavailable::MountUnknown] {
            let scan = task(tap_at(&mut app, &f, &i, Action::RefreshRootModules, 4));
            app.report_root_modules(RootReport { task: scan, access: RootAccess::Unknown("fixture access evidence".into()), result: Err(RootFailure::Unavailable(why.clone())) }, 5);
            assert_eq!(app.state.root_modules.view, RootView::Unavailable(why));
            assert_eq!(mutable_hits(&mut app, &f, &i), 0);
            let hits = &app.frame(&f, &i).hits;
            assert!(hits.iter().any(|hit| hit.action == Action::RefreshRootModules));
            assert!(hits.iter().any(|hit| hit.action == Action::Open(Screen::Mount)));
            assert!(hits.iter().any(|hit| hit.action == Action::Open(Screen::Decrypt)));
        }
        capture(&mut app, &f, &i, "root-unavailable");
    }

    #[test]
    fn failed_or_uncertain_changes_preserve_confirmed_cards_until_disk_refresh() {
        use skyward_root_modules::{Error, ErrorKind};
        let (f, i) = (fonts(), info());
        for (uncertain, permission) in [(false, true), (false, false), (true, false)] {
            let (dir, store) = store(&["one"]);
            let mut app = ready(&store, &f, &i);
            let first = row(&app, 0);
            let change = task(tap_at(&mut app, &f, &i, Action::RootModuleEnabled { row: first, enabled: false }, 2));
            let before = app.state.root_modules.snapshot.clone();
            let error = if permission {
                Error { kind: ErrorKind::PermissionDenied, context: "controlled write-before-change permission failure".into(), raw_os_error: Some(13), may_have_changed: false }
            } else if uncertain {
                let RootOperation::SetEnabled { key, .. } = &change.operation else { unreachable!() };
                store.set_enabled(key, false).unwrap();
                Error { kind: ErrorKind::Readback, context: "controlled readback failure after disk change".into(), raw_os_error: None, may_have_changed: true }
            } else {
                std::fs::write(dir.path().join("one/module.prop"), b"id=one\nname=Changed while pending\n").unwrap();
                let RootOperation::SetEnabled { key, .. } = &change.operation else { unreachable!() };
                store.set_enabled(key, false).unwrap_err()
            };
            assert_eq!(error.kind, if permission { ErrorKind::PermissionDenied } else if uncertain { ErrorKind::Readback } else { ErrorKind::StaleIdentity });
            assert_eq!(error.may_have_changed, uncertain);
            app.report_root_modules(RootReport { task: change, access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Err(RootFailure::Backend(error)) }, 3);
            assert!(matches!(app.state.root_modules.view, RootView::Failed(_)));
            assert_eq!(app.state.root_modules.snapshot, before);
            assert!(app.state.root_modules.pending.is_none());
            assert_eq!(mutable_hits(&mut app, &f, &i), 0);
            capture(&mut app, &f, &i, if permission { "root-write-permission" } else if uncertain { "root-uncertain" } else { "root-stale-identity" });
            let scan = task(tap_at(&mut app, &f, &i, Action::RefreshRootModules, 4));
            app.report_root_modules(scan_report(scan, &store), 5);
            assert_eq!(app.state.root_modules.view, RootView::Ready);
            assert_eq!(app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags.enabled, !uncertain);
        }
    }

    #[test]
    fn request_counter_exhaustion_never_wraps_or_leaves_live_controls() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        for modifying in [false, true] {
            let mut app = ready(&store, &f, &i);
            app.state.root_modules.next_sequence = u64::MAX;
            let first = row(&app, 0);
            let action = if modifying { Action::RootModuleEnabled { row: first, enabled: false } } else { Action::RefreshRootModules };
            assert!(tap_at(&mut app, &f, &i, action, 2).is_empty());
            assert!(matches!(app.state.root_modules.view, RootView::Failed(_)));
            assert_eq!(app.state.root_modules.next_sequence, u64::MAX);
            assert!(app.state.root_modules.pending.is_none());
            assert_eq!(mutable_hits(&mut app, &f, &i), 0);
        }
        let mut app = App::new(Screen::Home, W, H, PPD);
        app.state.root_modules.epoch = u64::MAX;
        assert!(tap_at(&mut app, &f, &i, Action::Open(Screen::RootModules), 3).is_empty());
        assert_eq!(app.state.root_modules.epoch, u64::MAX);
        assert!(matches!(app.state.root_modules.view, RootView::Failed(_)));
        assert_eq!(mutable_hits(&mut app, &f, &i), 0);
        assert!(tap_at(&mut app, &f, &i, Action::RefreshRootModules, 4).is_empty());
        assert!(matches!(app.state.root_modules.view, RootView::Failed(_)));
        assert_eq!(app.state.root_modules.next_sequence, u64::MAX);
    }

    #[test]
    fn long_cards_scroll_to_the_last_real_hit_without_overlap() {
        let (f, i) = (fonts(), info());
        let names: Vec<_> = (0..40).map(|n| format!("module-{n:02}")).collect();
        let borrowed: Vec<_> = names.iter().map(String::as_str).collect();
        let (dir, store) = store(&borrowed);
        for name in &names {
            std::fs::write(dir.path().join(name).join("module.prop"), format!("id={name}\nname={}\nversion=2026.11\nversionCode=103\nauthor=Skyward fixture\ndescription={}\n", "Long 模块名称 ".repeat(24), "有界说明 with multilingual words and details. ".repeat(24))).unwrap();
        }
        let mut app = ready(&store, &f, &i);
        let hits = app.frame(&f, &i).hits.clone();
        let controls: Vec<_> = hits.iter().filter(|hit| matches!(hit.action, Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_))).collect();
        assert_eq!(controls.len(), 80);
        assert!(controls.windows(2).all(|pair| pair[0].rect.y + pair[0].rect.h <= pair[1].rect.y));
        let first = row(&app, 0);
        capture(&mut app, &f, &i, "root-long-light-top");
        app.state.dark = true;
        app.refresh();
        capture(&mut app, &f, &i, "root-long-dark-top");
        app.state.dark = false;
        app.refresh();
        let last = row(&app, 39);
        let action = Action::RootModuleEnabled { row: last, enabled: false };
        let rect = app.frame(&f, &i).hits.iter().find(|hit| hit.action == action).unwrap().rect;
        assert!(rect.y > H as f32 * 3.0);
        scroll_to(&mut app, &f, rect.y - H as f32 / 2.0, 10);
        let (_, y) = spot(&mut app, &f, &i, action);
        assert!(y > app.theme().m.content_top && y < H as f32);
        capture(&mut app, &f, &i, "root-long-last-card");
        let change = task(tap_at(&mut app, &f, &i, action, 3000));
        let RootOperation::SetEnabled { key, .. } = change.operation else { unreachable!() };
        assert_eq!(key.directory(), "module-39");
        assert_ne!(first.snapshot.sequence, app.state.root_modules.next_sequence);
        assert!(!dir.path().join("module-39/disable").exists(), "a UI task does not write the marker");
    }

    #[test]
    fn leaving_pending_scan_invalidates_it_before_a_fresh_visit() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        let mut app = opened(Screen::RootModules, &f, &i);
        let old = app.state.root_modules.pending.clone().unwrap();
        assert!(app.key(Key::Back, 10).is_empty());
        assert_eq!(app.screen(), Screen::Home);
        assert!(app.state.root_modules.pending.is_none(), "departure invalidates UI work without cancelling the worker");
        assert!(app.state.root_modules.epoch > old.id.epoch);
        let left = app.state.root_modules.clone();
        app.report_root_modules(scan_report(old.clone(), &store), 11);
        assert_eq!(app.state.root_modules, left);
        let fresh = task(tap_at(&mut app, &f, &i, Action::Open(Screen::RootModules), 12));
        assert!(fresh.id.epoch > old.id.epoch);
        assert!(fresh.id.sequence > old.id.sequence);
        let waiting = app.state.root_modules.clone();
        app.report_root_modules(scan_report(old, &store), 13);
        assert_eq!(app.state.root_modules, waiting, "the prior visit cannot complete this visit's scan");
        app.report_root_modules(scan_report(fresh, &store), 14);
        assert_eq!(app.state.root_modules.view, RootView::Ready);
    }

    #[test]
    fn returning_from_mount_or_decrypt_starts_a_new_scan() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        for child in [Screen::Mount, Screen::Decrypt] {
            let mut app = opened(Screen::RootModules, &f, &i);
            let old = app.state.root_modules.pending.clone().unwrap();
            tap_at(&mut app, &f, &i, Action::Open(child), 10);
            assert_eq!(app.screen(), child);
            assert!(app.state.root_modules.pending.is_none());
            assert!(app.state.root_modules.epoch > old.id.epoch);
            let fx = if child == Screen::Decrypt {
                tap_at(&mut app, &f, &i, Action::Skip, 11)
            } else { app.key(Key::Back, 11) };
            assert_eq!(app.screen(), Screen::RootModules);
            let fresh = task(fx);
            assert!(fresh.id.epoch > old.id.epoch);
            assert!(fresh.id.sequence > old.id.sequence);
            let waiting = app.state.root_modules.clone();
            app.report_root_modules(scan_report(old, &store), 12);
            assert_eq!(app.state.root_modules, waiting);
            app.report_root_modules(scan_report(fresh, &store), 13);
            assert_eq!(app.state.root_modules.view, RootView::Ready);
        }
    }

    #[test]
    fn a_release_from_a_cached_root_card_is_ignored_on_another_page() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        let mut app = opened(Screen::RootModules, &f, &i);
        let scan = app.state.root_modules.pending.clone().unwrap();
        app.report_root_modules(scan_report(scan, &store), 1);
        let row = RootRow { snapshot: app.state.root_modules.snapshot_id.unwrap(), index: 0 };
        let cached = app.state.root_modules.clone();
        let (x, y) = spot(&mut app, &f, &i, Action::RootModuleRemove(row));
        assert!(app.touch(Touch::Down(x, y), &f, 2).is_empty());
        app.key(Key::Back, 3);
        assert_eq!(app.screen(), Screen::Home);
        // A confirmed cached snapshot is independent of which page is shown.
        // Keep it actionable to exercise the page guard on the stored press.
        app.state.root_modules = cached;
        let before = app.state.root_modules.clone();
        assert!(app.touch(Touch::Up, &f, 4).is_empty());
        assert_eq!(app.state.root_modules, before, "a stale release must not select a card on Home");
    }

    #[test]
    fn bottom_home_and_runtime_reset_clear_selection_and_pending_work() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        for reset in [false, true] {
            let mut app = opened(Screen::RootModules, &f, &i);
            let scan = app.state.root_modules.pending.clone().unwrap();
            app.report_root_modules(scan_report(scan, &store), 1);
            let row = RootRow { snapshot: app.state.root_modules.snapshot_id.unwrap(), index: 0 };
            tap_at(&mut app, &f, &i, Action::RootModuleRemove(row), 2);
            assert_eq!(app.state.root_modules.remove, Some(row));
            let epoch = app.state.root_modules.epoch;
            if reset { app.enter_recovery(); } else { bottom_home(&mut app, &f, &i, 10); }
            assert_recovery_home(&mut app, &f, &i);
            assert!(app.state.root_modules.remove.is_none());
            assert!(app.state.root_modules.pending.is_none());
            assert!(app.state.root_modules.epoch > epoch);
        }
        let mut app = opened(Screen::RootModules, &f, &i);
        let old = app.state.root_modules.pending.clone().unwrap();
        tap_at(&mut app, &f, &i, Action::Open(Screen::Mount), 20);
        bottom_home(&mut app, &f, &i, 30);
        assert_recovery_home(&mut app, &f, &i);
        assert!(app.state.root_modules.pending.is_none());
        let left = app.state.root_modules.clone();
        app.report_root_modules(scan_report(old, &store), 40);
        assert_eq!(app.state.root_modules, left);
    }

    #[test]
    fn toggle_uses_fresh_row_and_waits_for_backend_readback() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        let mut app = opened(Screen::RootModules, &f, &i);
        let scan = app.state.root_modules.pending.clone().unwrap();
        app.report_root_modules(scan_report(scan, &store), 1);
        let row = RootRow { snapshot: app.state.root_modules.snapshot_id.unwrap(), index: 0 };
        let key = app.state.root_modules.snapshot.as_ref().unwrap().modules[0].key.clone();
        let action = Action::RootModuleEnabled { row, enabled: false };
        let fx = tap(&mut app, &f, &i, action);
        let change = task(fx);
        assert_eq!(change.operation, RootOperation::SetEnabled { key: key.clone(), enabled: false });
        assert!(app.state.root_modules.pending.is_some());
        assert!(!app.frame(&f, &i).hits.iter().any(|h| matches!(h.action, Action::RootModuleEnabled { .. })));
        assert!(store.scan().unwrap().modules[0].flags.enabled, "UI requests work and retains the last confirmed state");
        assert!(app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags.enabled);
        let updated = store.set_enabled(&key, false).unwrap();
        app.report_root_modules(RootReport { task: change, access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Ok(RootOutcome::Changed(updated)) }, 2);
        assert!(!app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags.enabled);
        assert!(app.state.root_modules.pending.is_none());
        assert!(app.frame(&f, &i).hits.iter().any(|h| matches!(h.action, Action::RootModuleEnabled { enabled: true, .. })));
    }

    #[test]
    fn remove_requires_cancel_or_full_slider_and_keeps_files_until_backend_mark() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one"]);
        let mut app = opened(Screen::RootModules, &f, &i);
        let scan = app.state.root_modules.pending.clone().unwrap();
        app.report_root_modules(scan_report(scan, &store), 1);
        let row = RootRow { snapshot: app.state.root_modules.snapshot_id.unwrap(), index: 0 };
        let key = app.state.root_modules.snapshot.as_ref().unwrap().modules[0].key.clone();
        tap(&mut app, &f, &i, Action::RootModuleRemove(row));
        assert!(store.scan().unwrap().modules[0].flags.enabled);
        tap(&mut app, &f, &i, Action::RootModuleRemove(row));
        assert!(app.state.root_modules.remove.is_none(), "the same remove button cancels the prompt");
        tap(&mut app, &f, &i, Action::RootModuleRemove(row));
        assert!(app.frame(&f, &i).hits.iter().any(|h| h.action == Action::Confirm(Confirm::RootModuleRemove)), "selection reveals the full-slide confirmation");
        capture(&mut app, &f, &i, "root-remove-confirmation");
        assert!(tap(&mut app, &f, &i, Action::Confirm(Confirm::RootModuleRemove)).is_empty(), "a tap does not confirm removal");
        let track = app.frame(&f, &i).hits.iter().find(|h| h.action == Action::Confirm(Confirm::RootModuleRemove)).unwrap().rect;
        let y = track.centre().1 - app.top().1;
        assert!(app.touch(Touch::Down(track.x + track.h / 2.0, y), &f, 2).is_empty());
        assert!(app.touch(Touch::Move(track.x + track.w / 2.0, y), &f, 3).is_empty());
        assert!(app.touch(Touch::Up, &f, 4).is_empty(), "a partial slide is cancelled");
        let fx = swipe(&mut app, &f, &i, Confirm::RootModuleRemove);
        let change = task(fx);
        assert_eq!(change.operation, RootOperation::MarkRemove { key: key.clone() });
        assert!(!store.scan().unwrap().modules[0].flags.pending_remove, "the UI does not write the marker");
        let updated = store.mark_remove(&key).unwrap();
        app.report_root_modules(RootReport { task: change, access: RootAccess::Mounted { read_only: false, ce_unlocked: false }, result: Ok(RootOutcome::Changed(updated)) }, 2);
        assert!(app.state.root_modules.snapshot.as_ref().unwrap().modules[0].flags.pending_remove);
        assert!(!app.frame(&f, &i).hits.iter().any(|h| matches!(h.action, Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_))));
    }

    #[test]
    fn scan_report_renders_backend_modules_and_accepts_ce_locked_readable_data() {
        let (f, i) = (fonts(), info());
        let (_dir, store) = store(&["one", "two"]);
        let mut app = App::new(Screen::Home, W, H, PPD);
        let scan = task(tap(&mut app, &f, &i, Action::Open(Screen::RootModules)));
        let report = scan_report(scan, &store);
        let snapshot = match report.result.clone().unwrap() { RootOutcome::Scanned(s) => s, _ => unreachable!() };
        app.report_root_modules(report.clone(), 10);
        assert_eq!(app.state.root_modules.view, RootView::Ready);
        assert_eq!(app.state.root_modules.snapshot, Some(snapshot));
        assert!(app.state.root_modules.pending.is_none());
        let hits = &app.frame(&f, &i).hits;
        assert_eq!(hits.iter().filter(|h| matches!(h.action, Action::RootModuleEnabled { .. })).count(), 2);
        assert_eq!(hits.iter().filter(|h| matches!(h.action, Action::RootModuleRemove(_))).count(), 2);
        assert!(hits.iter().any(|h| h.action == Action::RefreshRootModules));
        let before = app.state.root_modules.clone();
        app.report_root_modules(report, 20);
        assert_eq!(app.state.root_modules, before, "duplicate report is ignored");
    }


    #[test]
    fn recovery_root_entry_starts_one_background_scan() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(recovery_start(false), W, H, PPD);
        assert_eq!(app.arrive(), vec![Effect::OpenData]);
        app.data_waiting(None);
        let root = Action::Open(Screen::RootModules);
        assert_eq!(app.frame(&f, &i).hits.iter().filter(|h| h.action == root).count(), 1);
        let fx = tap(&mut app, &f, &i, root);
        assert_eq!(app.screen(), Screen::RootModules);
        let [Effect::RootModules(task)] = fx.as_slice() else { panic!("one background scan: {fx:?}") };
        assert_eq!(task.id, RootRequestId { epoch: 1, sequence: 1 });
        assert_eq!(task.operation, RootOperation::Scan);
        assert!(app.arrive().is_empty(), "arrival while a scan runs does not duplicate it");
        let page = app.frame(&f, &i);
        assert_eq!(page.title, "Root 模块");
        assert!(page.back);
        assert!(!page.hits.iter().any(|h| matches!(h.action, Action::RefreshRootModules | Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_))));
    }
}
