//! Independent r8 QA at the public App/touch/report and RootModules seams.
//! Every module is scanned from a real disposable directory. No device I/O.
use skyward_info::{Boot, Cpu, DeviceInfo, Storage};
use skyward_root_modules::RootModules;
use skyward_ui::app::{
    Action, App, Confirm, Data, Effect, Key, RootAccess, RootFailure, RootOperation, RootOutcome,
    RootReport, RootRow, RootTask, RootUnavailable, RootView, Screen, Touch,
};
use skyward_ui::{Canvas, Fonts};
use std::fs;
use tempfile::TempDir;

const W: u32 = 360;
const H: u32 = 800;
const PPD: f32 = 1.0;

thread_local! {
    static FONTS: &'static Fonts = {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/fonts");
        Box::leak(Box::new(Fonts::load(
            format!("{dir}/MiSansVF.ttf"), 0,
            format!("{dir}/KirkMono-Regular.ttf"),
            format!("{dir}/LexendDeca-VariableFont_wght.ttf"),
        ).unwrap()))
    };
}

fn fonts() -> &'static Fonts {
    FONTS.with(|fonts| *fonts)
}

fn info() -> DeviceInfo {
    DeviceInfo {
        model: "QA TEST FIXTURE".into(),
        codename: "qa-fixture".into(),
        soc: None,
        cpu: Cpu {
            cores: 8,
            max_khz: None,
        },
        ram_kib: 8_388_608,
        panel: Some((W, H)),
        screen: None,
        os_version: None,
        android: None,
        locale: None,
        time_zone: None,
        security_patch: None,
        kernel: "QA HOST ONLY".into(),
        storage: Storage {
            total: 128_000_000_000,
            free: None,
        },
        battery: None,
        slot: None,
        snapshot: skyward_vab::SnapshotState::None,
        boot: Boot {
            unlocked: None,
            verified: None,
        },
    }
}

fn fixture(count: usize, long: bool) -> (TempDir, RootModules) {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..count {
        let name = format!("qa-{index:03}");
        let path = dir.path().join(&name);
        fs::create_dir(&path).unwrap();
        let title = if long {
            "QA long 模块名稱 with words ".repeat(30)
        } else {
            format!("QA fixture {index}")
        };
        let detail = if long {
            "多语言说明與 English description for the bounded card. ".repeat(25)
        } else {
            "Test fixture; never installed on a device".into()
        };
        fs::write(path.join("module.prop"), format!("id={name}\nname={title}\nversion=2026.11\nversionCode=103\nauthor=QA fixture\ndescription={detail}\n")).unwrap();
        fs::write(path.join("service.sh"), b"# QA fixture, never execute\n").unwrap();
    }
    let store = RootModules::at(dir.path());
    (dir, store)
}

fn task(effects: Vec<Effect>) -> RootTask {
    let mut tasks = effects.into_iter().filter_map(|e| match e {
        Effect::RootModules(t) => Some(t),
        Effect::Haptic => None,
        other => panic!("unexpected side effect {other:?}"),
    });
    let task = tasks.next().expect("one background Root task");
    assert!(tasks.next().is_none(), "no duplicate submission");
    task
}

fn report(app: &mut App, store: &RootModules, task: RootTask, now: u64) {
    let result = match &task.operation {
        RootOperation::Scan => store.scan().map(RootOutcome::Scanned),
        RootOperation::SetEnabled { key, enabled } => {
            store.set_enabled(key, *enabled).map(RootOutcome::Changed)
        }
        RootOperation::MarkRemove { key } => store.mark_remove(key).map(RootOutcome::Changed),
    }
    .map_err(skyward_ui::app::RootFailure::Backend);
    app.report_root_modules(
        RootReport {
            task,
            access: RootAccess::Mounted {
                read_only: false,
                ce_unlocked: false,
            },
            result,
        },
        now,
    );
}

fn ready(store: &RootModules) -> App {
    let mut app = App::new(Screen::RootModules, W, H, PPD);
    app.state.data = Data::Open;
    let scan = task(app.arrive());
    report(&mut app, store, scan, 1);
    app.frame(fonts(), &info());
    app
}

fn rect(app: &mut App, action: Action) -> skyward_ui::geom::Rect {
    app.frame(fonts(), &info())
        .hits
        .iter()
        .find(|hit| hit.action == action)
        .unwrap_or_else(|| panic!("missing control {action:?}"))
        .rect
}

fn tap(app: &mut App, action: Action, offset: f32, now: u64) -> Vec<Effect> {
    let r = rect(app, action);
    let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0 - offset);
    assert!(
        y > 80.0 && y < H as f32 - 24.0,
        "control must actually be on screen: {y}"
    );
    let mut fx = app.touch(Touch::Down(x, y), fonts(), now);
    fx.extend(app.touch(Touch::Up, fonts(), now + 20));
    fx
}

/// Move using within-panel gestures along the empty margin; no private scroll API.
fn scroll(app: &mut App, from: f32, to: f32, mut now: u64) -> u64 {
    let mut at = from;
    while (to - at).abs() > 0.01 {
        let delta = (to - at).clamp(-350.0, 350.0);
        let x = app.theme().m.margin / 2.0;
        let y = 600.0;
        app.touch(Touch::Down(x, y), fonts(), now);
        app.touch(Touch::Move(x, y - delta), fonts(), now + 100);
        app.touch(Touch::Move(x, y - delta), fonts(), now + 300);
        app.touch(Touch::Up, fonts(), now + 600);
        app.tick(now + 601);
        now += 800;
        at += delta;
    }
    now
}

fn pixels(app: &mut App, now: u64) -> Canvas {
    let mut canvas = Canvas::new(W, H);
    app.compose(&mut canvas, fonts(), &info(), "12:00", now);
    canvas
}

#[test]
fn touch_toggle_and_removal_round_trip_through_real_disk_without_optimism() {
    let (dir, store) = fixture(1, false);
    let mut app = ready(&store);
    let row = skyward_ui::app::RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 0,
    };
    let toggle = task(tap(
        &mut app,
        Action::RootModuleEnabled {
            row,
            enabled: false,
        },
        0.0,
        10,
    ));
    assert!(store.scan().unwrap().modules[0].flags.enabled);
    assert!(
        app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .enabled
    );
    assert!(!app.frame(fonts(), &info()).hits.iter().any(|h| matches!(
        h.action,
        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_)
    )));
    report(&mut app, &store, toggle, 100);
    assert!(!store.scan().unwrap().modules[0].flags.enabled);
    assert!(
        !app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .enabled
    );
    let row = skyward_ui::app::RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 0,
    };
    tap(&mut app, Action::RootModuleRemove(row), 0.0, 200);
    tap(&mut app, Action::RootModuleRemove(row), 0.0, 300);
    assert!(app.state.root_modules.remove.is_none());
    assert!(!dir.path().join("qa-000/remove").exists());
    tap(&mut app, Action::RootModuleRemove(row), 0.0, 400);
    let track = rect(&mut app, Action::Confirm(Confirm::RootModuleRemove));
    let knob = app.theme().m.knob;
    let y = track.y + track.h / 2.0;
    assert!(
        y < H as f32 - 24.0,
        "narrow confirmation is reachable without scrolling for a short card"
    );
    assert!(app
        .touch(Touch::Down(track.x + knob / 2.0, y), fonts(), 500)
        .is_empty());
    app.touch(Touch::Move(track.x + track.w / 2.0, y), fonts(), 550);
    assert!(
        app.touch(Touch::Up, fonts(), 600).is_empty(),
        "partial slide changes no marker"
    );
    assert!(!dir.path().join("qa-000/remove").exists());
    app.tick(1400);
    app.touch(Touch::Down(track.x + knob / 2.0, y), fonts(), 1500);
    app.touch(
        Touch::Move(track.x + track.w - knob / 2.0, y),
        fonts(),
        1600,
    );
    let remove = task(app.touch(Touch::Up, fonts(), 1700));
    assert!(!dir.path().join("qa-000/remove").exists());
    report(&mut app, &store, remove, 1800);
    assert!(store.scan().unwrap().modules[0].flags.pending_remove);
    assert!(
        app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .pending_remove
    );
    assert_eq!(
        fs::read(dir.path().join("qa-000/service.sh")).unwrap(),
        b"# QA fixture, never execute\n"
    );
    let mut names: Vec<_> = fs::read_dir(dir.path().join("qa-000"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["disable", "module.prop", "remove", "service.sh"]);
}

#[test]
fn enabling_a_disabled_disk_module_removes_only_the_disable_marker() {
    let (dir, store) = fixture(1, false);
    fs::write(dir.path().join("qa-000/disable"), "").unwrap();
    let prop = fs::read(dir.path().join("qa-000/module.prop")).unwrap();
    let mut app = ready(&store);
    let row = RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 0,
    };
    let enable = task(tap(
        &mut app,
        Action::RootModuleEnabled { row, enabled: true },
        0.0,
        100,
    ));
    assert!(dir.path().join("qa-000/disable").is_file());
    assert!(
        !app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .enabled
    );
    report(&mut app, &store, enable, 200);
    assert!(!dir.path().join("qa-000/disable").exists());
    assert!(
        app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .enabled
    );
    assert_eq!(
        fs::read(dir.path().join("qa-000/module.prop")).unwrap(),
        prop
    );
    assert_eq!(
        fs::read(dir.path().join("qa-000/service.sh")).unwrap(),
        b"# QA fixture, never execute\n"
    );
    assert!(!dir.path().join("qa-000/remove").exists());
}

#[test]
fn idle_prefetch_keeps_the_512_module_page_within_four_viewports_of_pixels() {
    let (_dir, store) = fixture(512, true);
    let mut app = ready(&store);
    let initial = app.frame(fonts(), &info()).canvas.data.len();
    let logical_rows = app.frame(fonts(), &info()).canvas.h;
    assert_eq!(
        app.state
            .root_modules
            .snapshot
            .as_ref()
            .unwrap()
            .modules
            .len(),
        512
    );
    assert!(
        logical_rows > H * 100,
        "the fixture must be much larger than a viewport"
    );
    for _ in 0..32 {
        app.draw_ahead(fonts(), &info());
    }
    let resident = app.frame(fonts(), &info()).canvas.data.len();
    let budget = (W * H * 4 * 4) as usize;
    eprintln!("512-module canvas: logical_rows={logical_rows}, initial_bytes={initial}, after_32_idle_prefetch_bytes={resident}, four_viewport_budget={budget}");
    assert!(resident <= budget,
        "idle prefetch must stay local instead of eventually retaining every module pixel: {resident} > {budget}");
    assert!(
        !app.draw_ahead(fonts(), &info()),
        "a locally ready long page must let the runtime sleep while offscreen rows remain undrawn"
    );
}

fn assert_window(app: &mut App, stage: &str) {
    let canvas = &app.frame(fonts(), &info()).canvas;
    let bytes = canvas.data.len();
    let rows = canvas.held();
    eprintln!(
        "{stage}: resident_bytes={bytes}, held={rows:?}, logical_rows={}",
        canvas.h
    );
    assert!(
        bytes <= (W * H * 4 * 4) as usize,
        "{stage}: pixel cache exceeds four viewports: {bytes}"
    );
}

#[test]
fn scrolling_back_and_forth_does_not_accumulate_the_32_module_page() {
    let (_dir, store) = fixture(32, false);
    let mut app = ready(&store);
    let row = RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 31,
    };
    let last = rect(&mut app, Action::RootModuleRemove(row));
    let offset = (last.y + last.h - (H as f32 - 64.0)).max(0.0);
    let mut now = 100;
    for pass in 0..3 {
        now = scroll(&mut app, 0.0, offset, now);
        pixels(&mut app, now);
        assert_window(&mut app, &format!("roundtrip-{pass}-bottom"));
        now = scroll(&mut app, offset, 0.0, now + 100);
        pixels(&mut app, now);
        assert_window(&mut app, &format!("roundtrip-{pass}-top"));
    }
}

#[test]
fn the_512th_module_toggle_and_full_removal_track_follow_the_scrolled_pixels() {
    let (dir, store) = fixture(512, false);
    let mut app = ready(&store);
    let row = RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 511,
    };
    let header = rect(
        &mut app,
        Action::RootModuleEnabled {
            row,
            enabled: false,
        },
    );
    let mut offset = (header.y + header.h - (H as f32 - 64.0)).max(0.0);
    let mut now = scroll(&mut app, 0.0, offset, 100);
    let rendered = pixels(&mut app, now);
    // The enabled switch's ink must actually appear beside the scrolled hit.
    let t = app.theme();
    let right = W as f32 - t.m.margin - t.m.inner;
    let left = (right - t.m.switch_w).max(0.0) as u32;
    let cy = header.y + header.h / 2.0 - offset;
    let mut accent_pixels = 0;
    for y in (cy - t.m.switch_h).max(0.0) as u32..(cy + t.m.switch_h).min(H as f32) as u32 {
        for x in left..right.min(W as f32) as u32 {
            let i = ((y * W + x) * 4) as usize;
            if rendered.data[i..i + 3] == [t.pal.accent.r, t.pal.accent.g, t.pal.accent.b] {
                accent_pixels += 1;
            }
        }
    }
    assert!(
        accent_pixels > 10,
        "scrolled enabled switch is missing beside its hit target"
    );
    assert_window(&mut app, "512-last-header");
    let change = task(tap(
        &mut app,
        Action::RootModuleEnabled {
            row,
            enabled: false,
        },
        offset,
        now + 50,
    ));
    assert!(
        matches!(change.operation, RootOperation::SetEnabled { ref key, enabled: false } if key.directory() == "qa-511")
    );
    report(&mut app, &store, change, now + 100);
    assert!(dir.path().join("qa-511/disable").is_file());
    assert!(!dir.path().join("qa-510/disable").exists());
    let row = RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 511,
    };
    let remove = rect(&mut app, Action::RootModuleRemove(row));
    let target = (remove.y + remove.h - (H as f32 - 64.0)).max(0.0);
    now = scroll(&mut app, offset, target, now + 200);
    offset = target;
    pixels(&mut app, now);
    tap(&mut app, Action::RootModuleRemove(row), offset, now + 50);
    let track = rect(&mut app, Action::Confirm(Confirm::RootModuleRemove));
    let target = (track.y + track.h - (H as f32 - 64.0)).max(0.0);
    now = scroll(&mut app, offset, target, now + 100);
    offset = target;
    pixels(&mut app, now);
    assert_window(&mut app, "512-last-confirmation");
    let y = track.y + track.h / 2.0 - offset;
    assert!(y > 80.0 && y < H as f32 - 24.0);
    let knob = app.theme().m.knob;
    app.touch(Touch::Down(track.x + knob / 2.0, y), fonts(), now + 50);
    app.touch(
        Touch::Move(track.x + track.w - knob / 2.0, y),
        fonts(),
        now + 150,
    );
    let removal = task(app.touch(Touch::Up, fonts(), now + 250));
    assert!(
        matches!(removal.operation, RootOperation::MarkRemove { ref key } if key.directory() == "qa-511")
    );
    report(&mut app, &store, removal, now + 300);
    assert!(dir.path().join("qa-511/remove").is_file());
    assert!(!dir.path().join("qa-510/remove").exists());
    assert!(dir.path().join("qa-511/service.sh").is_file());
    now = scroll(&mut app, offset, 0.0, now + 400);
    pixels(&mut app, now);
    assert_window(&mut app, "512-return-to-top");
}

#[test]
fn a_real_directory_disappearance_reports_failure_and_refresh_recovers() {
    let (dir, store) = fixture(1, false);
    let mut app = ready(&store);
    let row = RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 0,
    };
    let change = task(tap(
        &mut app,
        Action::RootModuleEnabled {
            row,
            enabled: false,
        },
        0.0,
        100,
    ));
    fs::rename(dir.path().join("qa-000"), dir.path().join("moved")).unwrap();
    report(&mut app, &store, change, 200);
    assert!(matches!(
        app.state.root_modules.view,
        RootView::Failed(RootFailure::Backend(_))
    ));
    assert!(
        app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .enabled,
        "failed write preserves confirmed UI state"
    );
    assert!(!dir.path().join("moved/disable").exists());
    assert!(!app.frame(fonts(), &info()).hits.iter().any(|h| matches!(
        h.action,
        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_)
    )));
    fs::rename(dir.path().join("moved"), dir.path().join("qa-000")).unwrap();
    let refresh = task(tap(&mut app, Action::RefreshRootModules, 0.0, 300));
    report(&mut app, &store, refresh, 400);
    assert_eq!(app.state.root_modules.view, RootView::Ready);
    assert!(
        app.state.root_modules.snapshot.as_ref().unwrap().modules[0]
            .flags
            .enabled
    );
}

#[test]
fn loading_empty_unavailable_readonly_and_cached_entries_expose_only_allowed_controls() {
    let (dir, store) = fixture(0, false);
    let mut app = App::new(Screen::RootModules, W, H, PPD);
    let scan = task(app.arrive());
    assert_eq!(app.state.root_modules.view, RootView::Loading);
    assert!(!app
        .frame(fonts(), &info())
        .hits
        .iter()
        .any(|h| matches!(h.action, Action::RefreshRootModules)));
    report(&mut app, &store, scan, 100);
    assert_eq!(app.state.root_modules.view, RootView::Ready);
    assert!(app
        .state
        .root_modules
        .snapshot
        .as_ref()
        .unwrap()
        .modules
        .is_empty());
    let refresh = task(tap(&mut app, Action::RefreshRootModules, 0.0, 200));
    app.report_root_modules(
        RootReport {
            task: refresh,
            access: RootAccess::Unmounted,
            result: Err(RootFailure::Unavailable(RootUnavailable::DataUnmounted)),
        },
        300,
    );
    assert_eq!(
        app.state.root_modules.view,
        RootView::Unavailable(RootUnavailable::DataUnmounted)
    );
    assert!(app
        .frame(fonts(), &info())
        .hits
        .iter()
        .any(|h| h.action == Action::Open(Screen::Mount)));
    assert!(app
        .frame(fonts(), &info())
        .hits
        .iter()
        .any(|h| h.action == Action::Open(Screen::Decrypt)));
    let module = dir.path().join("qa-cached");
    fs::create_dir(&module).unwrap();
    fs::write(
        module.join("module.prop"),
        "id=qa-cached\nname=QA cached module\n",
    )
    .unwrap();
    fs::write(module.join("initrc"), "# QA never executed\n").unwrap();
    let refresh = task(tap(&mut app, Action::RefreshRootModules, 0.0, 400));
    report(&mut app, &store, refresh, 500);
    assert_eq!(
        app.state
            .root_modules
            .snapshot
            .as_ref()
            .unwrap()
            .modules
            .len(),
        1
    );
    assert!(!app.frame(fonts(), &info()).hits.iter().any(|h| matches!(
        h.action,
        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_)
    )));
    fs::remove_file(module.join("initrc")).unwrap();
    let refresh = task(tap(&mut app, Action::RefreshRootModules, 0.0, 600));
    app.report_root_modules(
        RootReport {
            task: refresh,
            access: RootAccess::Mounted {
                read_only: true,
                ce_unlocked: false,
            },
            result: Ok(RootOutcome::Scanned(store.scan().unwrap())),
        },
        700,
    );
    assert!(app.state.root_modules.snapshot.as_ref().unwrap().read_only);
    assert!(!app.frame(fonts(), &info()).hits.iter().any(|h| matches!(
        h.action,
        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_)
    )));
    pixels(&mut app, 800);
}

fn bottom_home(app: &mut App, now: u64) {
    app.touch(Touch::Down(W as f32 / 2.0, H as f32 - 1.0), fonts(), now);
    app.touch(
        Touch::Move(W as f32 / 2.0, H as f32 - 81.0),
        fonts(),
        now + 25,
    );
    app.touch(
        Touch::Move(W as f32 / 2.0, H as f32 - 151.0),
        fonts(),
        now + 50,
    );
    app.touch(Touch::Up, fonts(), now + 55);
    app.tick(now + 1000);
}

fn assert_home(app: &mut App) {
    assert_eq!(app.screen(), Screen::Home);
    let f = app.frame(fonts(), &info());
    assert!(f
        .hits
        .iter()
        .any(|h| h.action == Action::Open(Screen::Install)));
    assert!(f
        .hits
        .iter()
        .any(|h| h.action == Action::Open(Screen::RootModules)));
    assert!(!f.hits.iter().any(|h| matches!(
        h.action,
        Action::Open(Screen::Desktop | Screen::Calculator | Screen::Clock)
    )));
}

#[test]
fn recovery_root_module_entry_back_home_and_delayed_report_never_expose_a_desktop() {
    let (_dir, store) = fixture(1, false);
    for initial in [Screen::Home, Screen::Desktop] {
        let mut app = App::new(initial, W, H, PPD);
        assert_home(&mut app);
        let mut clock = 100;
        for home_gesture in [false, true] {
            let r = rect(&mut app, Action::Open(Screen::RootModules));
            let offset = (r.y + r.h - (H as f32 - 64.0)).max(0.0);
            let now = scroll(&mut app, 0.0, offset, clock);
            let scan = task(tap(
                &mut app,
                Action::Open(Screen::RootModules),
                offset,
                now + 100,
            ));
            assert_eq!(app.screen(), Screen::RootModules);
            let pending = app.state.root_modules.pending.clone();
            app.frame(fonts(), &info());
            if home_gesture {
                bottom_home(&mut app, now + 500);
            } else {
                app.key(Key::Back, now + 500);
                app.key_up(Key::Back, now + 520);
            }
            assert_eq!(
                app.screen(),
                Screen::Home,
                "initial={initial:?}, home_gesture={home_gesture}, now={now}"
            );
            assert_home(&mut app);
            report(&mut app, &store, scan, now + 1600);
            assert_home(&mut app);
            assert!(app.state.root_modules.pending.is_none());
            assert!(pending.is_some());
            app.key(Key::Back, now + 2000);
            app.key_up(Key::Back, now + 2020);
            assert_home(&mut app);
            clock = now + 5000;
        }
    }
}

#[test]
fn decrypt_skip_done_back_and_fastboot_recovery_keep_the_recovery_root() {
    for done in [false, true] {
        let mut app = App::new(skyward_ui::app::recovery_start(true), W, H, PPD);
        assert_eq!(app.arrive(), vec![Effect::OpenData]);
        if done {
            app.data_waiting(None);
            assert_home(&mut app);
        } else {
            app.data_waiting(Some((0, skyward_ui::app::Keys::Digits)));
            assert_eq!(app.screen(), Screen::Decrypt, "the waiting owner still has a prompt");
            tap(&mut app, Action::Skip, 0.0, 1000);
        }
        assert_home(&mut app);
        app.key(Key::Back, 2000);
        app.key_up(Key::Back, 2020);
        assert_home(&mut app);
    }
    let mut decrypt = App::new(Screen::Decrypt, W, H, PPD);
    decrypt.arrive();
    decrypt.frame(fonts(), &info());
    decrypt.key(Key::Back, 1000);
    decrypt.key_up(Key::Back, 1020);
    assert_home(&mut decrypt);
    let mut fastboot = App::new(Screen::Fastboot, W, H, PPD);
    bottom_home(&mut fastboot, 1000);
    assert_eq!(fastboot.screen(), Screen::Fastboot);
    assert!(fastboot
        .frame(fonts(), &info())
        .hits
        .iter()
        .any(|hit| hit.action == Action::EnterRecovery));
    fastboot.enter_recovery();
    assert_home(&mut fastboot);
    fastboot.key(Key::Back, 3000);
    fastboot.key_up(Key::Back, 3020);
    assert_home(&mut fastboot);
}

#[test]
fn lock_wake_unlock_restores_the_real_root_page_then_back_returns_home() {
    let (_dir, store) = fixture(1, false);
    let mut app = App::new(Screen::Home, W, H, PPD);
    let r = rect(&mut app, Action::Open(Screen::RootModules));
    let offset = (r.y + r.h - (H as f32 - 64.0)).max(0.0);
    let now = scroll(&mut app, 0.0, offset, 1000);
    let scan = task(tap(
        &mut app,
        Action::Open(Screen::RootModules),
        offset,
        now + 100,
    ));
    report(&mut app, &store, scan, now + 200);
    let title = app.frame(fonts(), &info()).title;
    app.key(Key::Power, now + 1000);
    app.key_up(Key::Power, now + 1020);
    assert!(!app.display_on());
    app.key(Key::Power, now + 2000);
    app.key_up(Key::Power, now + 2020);
    assert!(app.display_on());
    let row = RootRow {
        snapshot: app.state.root_modules.snapshot_id.unwrap(),
        index: 0,
    };
    assert!(tap(&mut app, Action::RootModuleRemove(row), 0.0, now + 2500).is_empty());
    assert!(
        app.state.root_modules.remove.is_none(),
        "lock consumes the touch above the real Root control"
    );
    app.touch(Touch::Down(180.0, 650.0), fonts(), now + 3000);
    app.touch(Touch::Move(180.0, 100.0), fonts(), now + 3100);
    app.touch(Touch::Up, fonts(), now + 3110);
    app.tick(now + 4500);
    assert_eq!(app.frame(fonts(), &info()).title, title);
    tap(&mut app, Action::RootModuleRemove(row), 0.0, now + 4600);
    assert_eq!(
        app.state.root_modules.remove,
        Some(row),
        "unlock restores actual control input"
    );
    app.key(Key::Back, now + 5000);
    app.key_up(Key::Back, now + 5020);
    assert_home(&mut app);
}

#[test]
fn narrow_three_language_two_theme_controls_stay_separate_and_at_least_44dp_high() {
    let (_dir, store) = fixture(1, true);
    for lang in skyward_ui::Lang::ALL {
        for dark in [false, true] {
            let mut app = App::new(Screen::RootModules, 320, 760, PPD);
            app.state.lang = lang;
            app.state.dark = dark;
            app.state.data = Data::Open;
            let scan = task(app.arrive());
            report(&mut app, &store, scan, 1);
            let controls: Vec<_> = app
                .frame(fonts(), &info())
                .hits
                .iter()
                .filter(|hit| {
                    matches!(
                        hit.action,
                        Action::RootModuleEnabled { .. } | Action::RootModuleRemove(_)
                    )
                })
                .copied()
                .collect();
            assert_eq!(controls.len(), 2);
            for hit in &controls {
                assert!(hit.rect.x >= 0.0 && hit.rect.x + hit.rect.w <= 320.0);
                assert!(hit.rect.h >= 44.0 && hit.rect.w >= 44.0);
            }
            assert!(controls[0].rect.y + controls[0].rect.h <= controls[1].rect.y);
            let mut panel = Canvas::new(320, 760);
            app.compose(&mut panel, fonts(), &info(), "12:00", 1000);
            assert_eq!(panel.data.len(), 320 * 760 * 4);
        }
    }
}

#[test]
fn idle_after_whole_frame_export_releases_pixels_and_preserves_the_visible_page() {
    let (_dir, store) = fixture(32, false);
    let mut app = ready(&store);
    let before = pixels(&mut app, 1000);
    let budget = (W * H * 4 * 4) as usize;
    let exported_bytes = {
        let exported = &app.whole_frame(fonts(), &info()).canvas;
        assert!(exported.whole(), "explicit export must contain every logical row");
        assert!(exported.h > H * 4, "use a real page larger than the cache budget");
        assert_eq!(exported.data.len(), (W * exported.h * 4) as usize);
        exported.data.len()
    };
    let mut settled_at = None;
    for call in 1..=32 {
        if !app.draw_ahead(fonts(), &info()) {
            settled_at = Some(call);
            break;
        }
    }
    assert!(settled_at.is_some(), "idle prefetch must eventually let the runtime sleep");
    let canvas = &app.frame(fonts(), &info()).canvas;
    eprintln!(
        "explicit export then idle: exported_bytes={exported_bytes}, settled_at={settled_at:?}, resident_bytes={}, capacity_bytes={}, budget={budget}",
        canvas.data.len(), canvas.data.capacity()
    );
    assert!(canvas.data.len() <= budget, "ordinary idle must release exported pixel rows");
    assert!(canvas.data.capacity() <= budget, "ordinary idle must release the export allocation");
    assert!(!app.draw_ahead(fonts(), &info()), "settled idle must stay settled");
    let after = pixels(&mut app, 1000);
    assert_eq!(after.data, before.data, "releasing the full export must preserve the visible page pixels");
}
