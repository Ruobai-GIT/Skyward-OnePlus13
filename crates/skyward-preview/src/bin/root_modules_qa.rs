//! r8 QA previews. Uses the production App, Canvas and bundled fonts.
//! Inputs are deliberately labelled on-disk fixtures, never system modules.
use anyhow::{bail, Context, Result};
use skyward_info::{Boot, Cpu, DeviceInfo, Storage};
use skyward_root_modules::RootModules;
use skyward_ui::app::{
    Action, App, Confirm, Data, Effect, RootAccess, RootFailure, RootOutcome, RootReport, RootRow,
    RootTask, RootUnavailable, Screen, Touch,
};
use skyward_ui::{Canvas, Fonts, Lang, Rgba};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

fn main() -> Result<()> {
    let out = PathBuf::from(
        std::env::args()
            .nth(1)
            .context("usage: root_modules_qa OUTPUT_DIRECTORY")?,
    );
    fs::create_dir_all(&out)?;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fonts = Fonts::load(
        root.join("resources/fonts/MiSansVF.ttf"),
        0,
        root.join("resources/fonts/KirkMono-Regular.ttf"),
        root.join("resources/fonts/LexendDeca-VariableFont_wght.ttf"),
    )?;
    fs::write(out.join("FIXTURE-NOT-DEVICE.txt"), "TEST FIXTURE / 测试夹具 / 測試夾具\nAll PNGs are host-rendered production App previews. No phone was operated. Modules under fixtures/ are synthetic files and are never installed or executed. The footer is added outside the application viewport.\n")?;
    let mut manifest = String::from("filename\tstate\tlanguage\ttheme\tviewport\tscroll_offset\tresident_canvas_bytes\tlogical_page_rows\n");
    let cases = [
        "cards",
        "long",
        "confirm",
        "long-confirm",
        "loading",
        "empty",
        "unavailable",
        "error",
        "busy",
        "readonly",
        "cached",
        "pending-remove",
    ];
    for case in cases {
        let store = fixture(&out.join("fixtures").join(case), case)?;
        for lang in Lang::ALL {
            for dark in [false, true] {
                let (w, h) = if case == "cards" {
                    (420, 900)
                } else {
                    (320, 760)
                };
                let info = info(w, h);
                let mut app = App::new(Screen::RootModules, w, h, 1.0);
                app.state.lang = lang;
                app.state.dark = dark;
                app.state.data = if case == "unavailable" {
                    Data::Closed
                } else {
                    Data::Open
                };
                let scan = root_task(app.arrive())?;
                if case != "loading" {
                    let result = match case {
                        "unavailable" => {
                            Err(RootFailure::Unavailable(RootUnavailable::DataUnmounted))
                        }
                        "error" => Err(RootFailure::Worker(
                            "QA fixture: background worker read failed; refresh to retry".into(),
                        )),
                        _ => Ok(RootOutcome::Scanned(store.scan()?)),
                    };
                    app.report_root_modules(
                        RootReport {
                            task: scan,
                            access: if case == "unavailable" {
                                RootAccess::Unmounted
                            } else {
                                RootAccess::Mounted {
                                    read_only: case == "readonly",
                                    ce_unlocked: false,
                                }
                            },
                            result,
                        },
                        1,
                    );
                }
                let mut offset = 0.0;
                let mut now = 100;
                if matches!(case, "confirm" | "long-confirm" | "busy") {
                    let row = RootRow {
                        snapshot: app
                            .state
                            .root_modules
                            .snapshot_id
                            .context("scanned fixture")?,
                        index: 0,
                    };
                    let action = if case == "busy" {
                        Action::RootModuleEnabled {
                            row,
                            enabled: false,
                        }
                    } else {
                        Action::RootModuleRemove(row)
                    };
                    let r = control(&mut app, &fonts, &info, action)?;
                    let target = (r.y + r.h - (h as f32 - 48.0)).max(0.0);
                    now = scroll(&mut app, &fonts, h, offset, target, now);
                    offset = target;
                    let x = r.x + r.w / 2.0;
                    let y = r.y + r.h / 2.0 - offset;
                    app.frame(&fonts, &info);
                    app.touch(Touch::Down(x, y), &fonts, now);
                    let effects = app.touch(Touch::Up, &fonts, now + 20);
                    if case == "busy" {
                        root_task(effects)?;
                    }
                    now += 100;
                    if case != "busy" {
                        let track = control(
                            &mut app,
                            &fonts,
                            &info,
                            Action::Confirm(Confirm::RootModuleRemove),
                        )?;
                        let target = (track.y + track.h - (h as f32 - 48.0)).max(0.0);
                        now = scroll(&mut app, &fonts, h, offset, target, now);
                        offset = target;
                    }
                }
                app.tick(now + 1500);
                let mut panel = Canvas::new(w, h);
                app.compose(&mut panel, &fonts, &info, "12:00", now + 1500);
                let (resident, logical) = {
                    let frame = app.frame(&fonts, &info);
                    (frame.canvas.data.len(), frame.canvas.h)
                };
                // The annotation is outside the UI's viewport, never over a control.
                let mut annotated = Canvas::new(w, h + 30);
                annotated.clear(Rgba::rgb(0x16, 0x23, 0x31));
                annotated.put(&panel, 0);
                annotated.text_center(
                    &fonts.heading,
                    "TEST FIXTURE · HOST PNG · 非真机",
                    w as f32 / 2.0,
                    h as f32 + 15.0,
                    10.0,
                    Rgba::rgb(0xff, 0xff, 0xff),
                );
                let theme = if dark { "dark" } else { "light" };
                let file = format!("qa-{case}-{}-{theme}-{w}.png", lang.tag());
                write_png(&out.join(&file), &annotated)?;
                manifest.push_str(&format!(
                    "{file}\t{case}\t{}\t{theme}\t{w}x{h}\t{offset:.2}\t{resident}\t{logical}\n",
                    lang.tag()
                ));
            }
        }
    }
    fs::write(out.join("preview-index.tsv"), manifest)?;
    println!("72 host PNG previews written to {}", out.display());
    Ok(())
}

fn fixture(path: &Path, case: &str) -> Result<RootModules> {
    fs::create_dir_all(path)?;
    let count = if matches!(case, "empty" | "loading" | "unavailable" | "error") {
        0
    } else if case == "cards" {
        3
    } else {
        1
    };
    for index in 0..count {
        let name = format!("qa-{index:03}");
        let dir = path.join(&name);
        fs::create_dir_all(&dir)?;
        let long = matches!(case, "long" | "long-confirm" | "readonly");
        let title = if long {
            "[QA] 超长模组名稱 / Long module title ".repeat(25)
        } else {
            format!("[QA] 模块模組 Module {}", index + 1)
        };
        let desc = if long {
            "[QA] 多语言长说明與 English description. 用于检查窄屏换行、卡片边界与滑轨。 "
                .repeat(25)
        } else {
            "[QA] 测试夹具，非已安装模块。Test fixture, never installed on a device.".into()
        };
        fs::write(dir.join("module.prop"), format!("id={name}\nname={title}\nversion=2026.11\nversionCode=103\nauthor=QA fixture\ndescription={desc}\n"))?;
        fs::write(dir.join("service.sh"), "# QA fixture; never execute\n")?;
        if case == "cached" {
            fs::write(dir.join("initrc"), "# QA fixture\n")?;
        }
        if case == "pending-remove" || (case == "cards" && index == 2) {
            fs::write(dir.join("remove"), "")?;
        }
        if case == "cards" && index == 1 {
            fs::write(dir.join("disable"), "")?;
        }
    }
    Ok(RootModules::at(path))
}

fn root_task(effects: Vec<Effect>) -> Result<RootTask> {
    let tasks: Vec<_> = effects
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::RootModules(task) => Some(task),
            _ => None,
        })
        .collect();
    if tasks.len() != 1 {
        bail!("expected one public Root task; got {}", tasks.len());
    }
    Ok(tasks.into_iter().next().expect("one task"))
}

fn control(
    app: &mut App,
    fonts: &Fonts,
    info: &DeviceInfo,
    action: Action,
) -> Result<skyward_ui::geom::Rect> {
    app.frame(fonts, info)
        .hits
        .iter()
        .find(|hit| hit.action == action)
        .map(|hit| hit.rect)
        .with_context(|| format!("fixture control {action:?}"))
}

fn scroll(app: &mut App, fonts: &Fonts, h: u32, from: f32, to: f32, mut now: u64) -> u64 {
    let mut at = from;
    while (to - at).abs() > 0.01 {
        let step = (to - at).clamp(-300.0, 300.0);
        let x = app.theme().m.margin / 2.0;
        let y = h as f32 - 160.0;
        app.touch(Touch::Down(x, y), fonts, now);
        app.touch(Touch::Move(x, y - step), fonts, now + 100);
        app.touch(Touch::Move(x, y - step), fonts, now + 300);
        app.touch(Touch::Up, fonts, now + 600);
        app.tick(now + 601);
        at += step;
        now += 800;
    }
    now
}

fn write_png(path: &Path, canvas: &Canvas) -> Result<()> {
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(path)?), canvas.w, canvas.h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&canvas.data)?;
    Ok(())
}

fn info(w: u32, h: u32) -> DeviceInfo {
    DeviceInfo {
        model: "QA TEST FIXTURE".into(),
        codename: "qa-fixture".into(),
        soc: None,
        cpu: Cpu {
            cores: 8,
            max_khz: None,
        },
        ram_kib: 8_388_608,
        panel: Some((w, h)),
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
