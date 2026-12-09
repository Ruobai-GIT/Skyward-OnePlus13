//! Root module cards use the Recovery page's metrics and controls.
use super::*;
use crate::app::{RootFailure, RootOperation, RootRow, RootUnavailable, RootView, RootAccess};
use skyward_root_modules::{Capability, Module};

pub const TITLE: Text = crate::lang::legacy(["Root 模块", "Root 模組", "Root modules"]);
const DEFERRED: Text = crate::lang::legacy(["开关与卸载标记将在下次启动系统时生效", "開關與卸載標記將在下次啟動系統時生效", "Enable, disable and removal markers take effect on the next system boot"]);
const REMOVE: Text = crate::lang::legacy(["卸载", "解除安裝", "Remove"]);
const CANCEL: Text = crate::lang::legacy(["取消卸载", "取消解除安裝", "Cancel removal"]);
const CONFIRM: Text = crate::lang::legacy(["将为此模块写入卸载标记，下次启动系统时由 Root 框架处理。现在保留模块文件。", "將為此模組寫入解除安裝標記，下次啟動系統時由 Root 框架處理。目前保留模組檔案。", "Mark this module for removal by the Root framework on the next system boot. Its files remain for now."]);
const CACHED: Text = crate::lang::legacy(["此模块含提前启动内容，请在系统内的 Root 管理器中管理", "此模組含提前啟動內容，請在系統內的 Root 管理器中管理", "This module has early-boot content. Manage it in the system's Root manager"]);
const UNCONFIRMED: Text = crate::lang::legacy(["操作结果尚未确认，请刷新核对磁盘状态", "操作結果尚未確認，請重新整理核對磁碟狀態", "The result is unconfirmed. Refresh to check the on-disk state"]);

pub fn render(cx: &Ctx) -> Frame {
    // Measure with no pixel storage, then draw only the requested band. Both
    // passes use the same layout, including the expanded removal confirmation.
    let mut measure = Canvas::band(cx.t.m.w, u32::MAX, 0..0, 0..0, cx.t.pal.bg);
    let bottom = content(&mut measure, cx, &mut Vec::new());
    let mut c = sheet(cx, fitted(cx.t, bottom), cx.t.pal.bg);
    let mut hits = Vec::new();
    content(&mut c, cx, &mut hits);
    Frame::new(cx.t, c, hits, cx.state.lang.pick(TITLE), cx.t.m.content_top)
}

fn content(c: &mut Canvas, cx: &Ctx, hits: &mut Vec<Hit>) -> f32 {
    let (t, f, l, root) = (cx.t, cx.f, cx.state.lang, &cx.state.root_modules);
    let m = &t.m;
    let mut y = widgets::paragraph(c, t, f, m.content_top, l.pick(DEFERRED)) + m.card_gap;
    let busy = root.pending.is_some();
    let loading = match root.pending.as_ref().map(|task| &task.operation) {
        Some(RootOperation::SetEnabled { .. } | RootOperation::MarkRemove { .. }) => l.pick(crate::lang::legacy(["正在保存标记，等待回读", "正在儲存標記，等待回讀", "Saving marker; waiting for readback"])),
        _ => l.pick(crate::lang::legacy(["正在读取模块", "正在讀取模組", "Reading modules"])),
    };
    let refresh = if busy { loading } else { l.pick(crate::lang::legacy(["刷新模块列表", "重新整理模組清單", "Refresh modules"])) };
    let block = widgets::list(c, t, f, y, &[Row::new(refresh).trail(if busy { Trail::None } else { Trail::Arrow })]);
    if !busy { hits.push(Hit { rect: block.rows[0], action: Action::RefreshRootModules }); }
    y = block.bottom + m.card_gap;
    match &root.view {
        RootView::Idle | RootView::Loading => {}
        RootView::Unavailable(why) => y = widgets::paragraph(c, t, f, y, unavailable(l, why)) + m.card_gap,
        RootView::Failed(why) => {
            y = widgets::paragraph(c, t, f, y, l.pick(crate::lang::legacy(["读取或修改失败，请刷新后重试", "讀取或修改失敗，請重新整理後重試", "Reading or updating failed. Refresh before trying again"]))) + m.card_gap;
            let detail = match why {
                RootFailure::Unavailable(why) => unavailable(l, why).to_string(),
                RootFailure::Backend(error) if error.may_have_changed => format!("{}\n{}", l.pick(UNCONFIRMED), error),
                RootFailure::Backend(error) => error.to_string(),
                RootFailure::Worker(why) => why.clone(),
            };
            y = widgets::paragraph(c, t, f, y, &detail) + m.card_gap;
        }
        RootView::Ready => {
            if let Some(snapshot) = &root.snapshot
                && snapshot.modules.is_empty() && snapshot.issues.is_empty() {
                y = widgets::paragraph(c, t, f, y, l.pick(crate::lang::legacy(["未发现已安装的模块", "未發現已安裝的模組", "No installed modules found"]))) + m.card_gap;
            }
        }
    }
    if let Some(notice) = &root.notice { y = widgets::paragraph(c, t, f, y, notice) + m.card_gap; }
    if let Some(snapshot) = &root.snapshot {
        if matches!(root.access, Some(RootAccess::Mounted { ce_unlocked: false, .. })) {
            y = widgets::footnote(c, t, f, y, l.pick(crate::lang::legacy(["内部存储未解锁，模块目录可读取", "內部儲存空間未解鎖，模組目錄可讀取", "Internal storage is locked; the module directory is readable"]))) + m.card_gap;
        }
        if snapshot.read_only || matches!(root.access, Some(RootAccess::Mounted { read_only: true, .. })) {
            y = widgets::footnote(c, t, f, y, l.pick(crate::lang::legacy(["模块目录为只读，当前仅可查看", "模組目錄為唯讀，目前僅可檢視", "The module directory is read-only. Viewing only"]))) + m.card_gap;
        }
        if !snapshot.issues.is_empty() {
            let heading = format!("{} ({})", l.pick(crate::lang::legacy(["部分目录读取失败", "部分目錄讀取失敗", "Some entries could not be read"])), snapshot.issues.len());
            let details = snapshot.issues.iter().take(8).map(|issue| format!("{}: {}", issue.entry, issue.error)).collect::<Vec<_>>().join("\n");
            let block = widgets::list(c, t, f, y, &[Row::new(&heading).subtitle(&details).trail(Trail::None)]);
            y = block.bottom + m.card_gap;
        }
        if let Some(snapshot_id) = root.snapshot_id {
            for (index, module) in snapshot.modules.iter().enumerate() {
                let row = RootRow { snapshot: snapshot_id, index };
                y = card(c, cx, y, row, module, hits) + m.card_gap;
            }
        }
    }
    let mut rows = vec![(Row::new(l.pick(crate::lang::legacy(["检查挂载", "檢查掛載", "Check mounts"]))), Action::Open(Screen::Mount))];
    if !matches!(cx.state.data, Data::Erased) {
        rows.push((Row::new(l.pick(DECRYPT)), Action::Open(Screen::Decrypt)));
    }
    let block = widgets::list(c, t, f, y, &rows.iter().map(|(row, _)| *row).collect::<Vec<_>>());
    hits.extend(block.rows.into_iter().zip(rows).map(|(rect, (_, action))| Hit { rect, action }));
    widgets::footnote(c, t, f, block.bottom, l.pick(crate::lang::legacy([
        "本版仅管理通用标记，不确认框架品牌，也不更新提前启动缓存。含 initrc/preinit 的模块仅可查看。全局 initrc.d、/metadata 残留缓存和框架自定义布局未纳入扫描。",
        "本版僅管理通用標記，不確認框架品牌，也不更新提前啟動快取。含 initrc/preinit 的模組僅可檢視。全域 initrc.d、/metadata 殘留快取及框架自訂配置未納入掃描。",
        "This page manages common markers, without identifying the Root framework or updating early-boot caches. Modules with initrc/preinit are view-only. Global initrc.d, leftover /metadata caches and framework-specific layouts are outside this scan.",
    ])))
}

fn unavailable(l: Lang, why: &RootUnavailable) -> &'static str {
    l.pick(match why {
        RootUnavailable::DataUnmounted => crate::lang::legacy(["数据分区尚未挂载，请检查挂载后刷新", "資料分割區尚未掛載，請檢查掛載後重新整理", "Data is not mounted. Check mounts and refresh"]),
        RootUnavailable::DirectoryMissing => crate::lang::legacy(["模块目录不存在，请核对 Root 框架和挂载情况", "模組目錄不存在，請核對 Root 框架與掛載狀態", "Module directory is missing. Check the Root framework and mounts"]),
        RootUnavailable::PermissionDenied => crate::lang::legacy(["读取模块目录失败：权限受限", "讀取模組目錄失敗：權限受限", "Module directory access denied"]),
        RootUnavailable::KeyUnavailable => crate::lang::legacy(["模块目录的解锁密钥尚未就绪", "模組目錄的解鎖金鑰尚未就緒", "The module directory's unlock key is not available"]),
        RootUnavailable::MountUnknown => crate::lang::legacy(["尚未确认数据挂载状态，请检查挂载后刷新", "尚未確認資料掛載狀態，請檢查掛載後重新整理", "Data mount state is unknown. Check mounts and refresh"]),
    })
}

fn card(c: &mut Canvas, cx: &Ctx, top: f32, row: RootRow, module: &Module, hits: &mut Vec<Hit>) -> f32 {
    let (t, f, l, root) = (cx.t, cx.f, cx.state.lang, &cx.state.root_modules);
    let m = &t.m;
    let (left, right) = (m.margin + m.inner, m.w as f32 - m.margin - m.inner);
    let width = right - left;
    let active = root.actionable(row).is_some();
    let selected = active && root.remove == Some(row);
    let mut lines: Vec<(String, Rgba)> = Vec::new();
    let metadata = [&module.metadata.version[..], &module.metadata.author[..]].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
    if !metadata.is_empty() { lines.push((metadata, t.pal.value)); }
    let mut description = widgets::wrap(c, &f.body, &module.metadata.description, m.sub_px, width);
    if description.len() > 6 {
        description.truncate(6);
        description.last_mut().expect("six lines").push('…');
    }
    lines.extend(description.into_iter().map(|s| (s, t.pal.subtitle)));
    let status = l.pick(if module.flags.pending_remove {
        crate::lang::legacy(["待卸载（下次启动系统时移除）", "待解除安裝（下次啟動系統時移除）", "Pending removal (removed on next system boot)"])
    } else if module.flags.enabled {
        crate::lang::legacy(["已启用", "已啟用", "Enabled"])
    } else {
        crate::lang::legacy(["已停用（下次启动系统时生效）", "已停用（下次啟動系統時生效）", "Disabled (takes effect on next system boot)"])
    });
    lines.extend(widgets::wrap(c, &f.body, status, m.sub_px, width).into_iter().map(|s| (s, if module.flags.pending_remove { t.pal.danger } else { t.pal.value })));
    lines.push((format!("{}: {}", l.pick(crate::lang::legacy(["目录", "目錄", "Directory"])), module.key.directory()), t.pal.value));
    if matches!(module.capability, Capability::CachedBootContent { .. }) {
        lines.extend(widgets::wrap(c, &f.body, l.pick(CACHED), m.sub_px, width).into_iter().map(|s| (s, t.pal.value)));
    }
    for warning in module.warnings.iter().take(4) {
        lines.extend(widgets::wrap(c, &f.body, warning, m.sub_px, width).into_iter().take(3).map(|s| (s, t.pal.value)));
    }
    let remove_top = top + m.row_h + lines.len() as f32 * m.sub_pitch + m.inner;
    let bottom = remove_top + m.row_h;
    c.fill_round_rect(m.margin, top, m.w as f32 - 2.0 * m.margin, bottom - top, m.card_radius, t.pal.card);
    let name = if module.metadata.name.is_empty() { module.key.directory() } else { &module.metadata.name };
    c.text_vc(&f.heading, name, left, top + m.row_h / 2.0, m.row_title_px, if active { t.pal.text } else { t.pal.value }, Some(width - m.switch_w - m.value_gap));
    let mut quiet = *t;
    quiet.pal.accent = t.pal.value;
    quiet.pal.switch_off = t.pal.track;
    widgets::switch(c, if active { t } else { &quiet }, right, top + m.row_h / 2.0, module.flags.enabled);
    let mut y = top + m.row_h;
    for (line, color) in lines {
        c.text_top(&f.body, &line, left, y, m.sub_px, color, Some(width));
        y += m.sub_pitch;
    }
    let remove = Rect::new(m.margin, remove_top, m.w as f32 - 2.0 * m.margin, m.row_h);
    c.text_vc(&f.heading, l.pick(if selected { CANCEL } else { REMOVE }), left, remove_top + m.row_h / 2.0, m.row_title_px, if active { t.pal.danger } else { t.pal.value }, Some(width));
    if active {
        hits.push(Hit { rect: Rect::new(m.margin, top, m.w as f32 - 2.0 * m.margin, m.row_h), action: Action::RootModuleEnabled { row, enabled: !module.flags.enabled } });
        hits.push(Hit { rect: remove, action: Action::RootModuleRemove(row) });
    }
    if selected {
        let detail = format!("{}\n{}: {}\n{}", name, l.pick(crate::lang::legacy(["目录", "目錄", "Directory"])), module.key.directory(), l.pick(CONFIRM));
        let y = widgets::paragraph(c, t, f, bottom, &detail) + m.card_gap;
        let (label, danger) = confirm_label(Confirm::RootModuleRemove, cx.state);
        let track = widgets::confirm(c, t, f, y, label, danger, cx.state.confirm);
        hits.push(Hit { rect: track, action: Action::Confirm(Confirm::RootModuleRemove) });
        track.y + track.h
    } else { bottom }
}
