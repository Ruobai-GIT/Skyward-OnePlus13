//! A creation page using the Recovery cards, type and keyboard.
use super::*;
use crate::app::{CreateKind, Dock};

pub const TITLE: Text = crate::lang::legacy(["新建项目", "新增項目", "Create entry"]);
const FILE: Text = crate::lang::legacy(["空文件", "空檔案", "Empty file"]);
const FOLDER: Text = crate::lang::legacy(["文件夹", "資料夾", "Folder"]);
const CREATE: Text = crate::lang::legacy(["创建", "建立", "Create"]);
const BUSY: Text = crate::lang::legacy(["正在创建，请等待结果", "正在建立，請等待結果", "Creating; waiting for the result"]);

/// Add two explicit creation choices without altering sort or clipboard rows.
/// The runtime repeats the read-only destination check before any I/O.
pub(super) fn extend_files_dock(cx: &Ctx, dock: &mut Dock) {
    let s = cx.state;
    if s.selection.is_some() || s.clip.is_some() || Path::new(&s.files.path).starts_with(crate::app::USB_DRIVE) { return; }
    let (t, f, l) = (cx.t, cx.f, s.lang);
    let (bar, rects) = widgets::dock_bar(t, f, files::page(t), &[
        l.pick(crate::lang::legacy(["新建文件夹", "新增資料夾", "New folder"])),
        l.pick(crate::lang::legacy(["新建空文件", "新增空檔案", "New empty file"])),
    ]);
    let offset = dock.canvas.h;
    dock.canvas.resize(offset + bar.h);
    dock.canvas.put(&bar, offset as i32);
    dock.hits.extend(hits(&rects, &[Action::BeginCreate(CreateKind::Folder), Action::BeginCreate(CreateKind::File)]).into_iter().map(|mut h| { h.rect.y += offset as f32; h }));
}

pub fn render(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let Some(draft) = &s.create else { return Frame::new(t, page(cx), Vec::new(), l.pick(TITLE), t.m.content_top); };
    let mut measure = Canvas::band(t.m.w, u32::MAX, 0..0, 0..0, t.pal.bg);
    let (bottom, _) = content(&mut measure, cx, &mut Vec::new());
    let keyboard_h = widgets::keyboard_height(t).ceil() as u32;
    let mut c = sheet(cx, fitted(t, bottom + keyboard_h as f32), t.pal.bg);
    let mut out = Vec::new();
    let (_, caret) = content(&mut c, cx, &mut out);
    let mut keyboard = Canvas::filled(t.m.w, keyboard_h, t.pal.bg);
    let caps = widgets::keyboard(&mut keyboard, t, f, l, 0.0, s.layer, s.key_held(), l.pick(CREATE));
    let keys = if draft.busy { Vec::new() } else { caps.into_iter().map(|(rect, cap)| Hit { rect, action: Action::Type(cap) }).collect() };
    Frame { caret: (!draft.busy).then_some(caret), dock: Some(Dock { canvas: keyboard, hits: keys }), ..Frame::new(t, c, out, l.pick(TITLE), t.m.content_top) }
}

fn content(c: &mut Canvas, cx: &Ctx, out: &mut Vec<Hit>) -> (f32, widgets::Caret) {
    let (t, f, l) = (cx.t, cx.f, cx.state.lang);
    let draft = cx.state.create.as_ref().expect("create page draft");
    let (mut y, caret) = widgets::text_field(c, t, f, t.m.content_top, &draft.name);
    // Display paths literally, but escape control characters to keep rows intact.
    let into = draft.into.escape_debug().to_string();
    y = widgets::footnote(c, t, f, y, &into) + t.m.dp(8.0);
    let row = Rect::new(t.m.margin, y, t.m.w as f32 - 2.0 * t.m.margin, t.m.dp(48.0));
    let choices = widgets::choices(c, t, f, row, &[l.pick(FOLDER), l.pick(FILE)], Some(if draft.kind == CreateKind::Folder { 0 } else { 1 }), None);
    if !draft.busy { out.extend(hits(&choices, &[Action::BeginCreate(CreateKind::Folder), Action::BeginCreate(CreateKind::File)])); }
    y += row.h + t.m.dp(8.0);
    if draft.busy { y = widgets::paragraph(c, t, f, y, l.pick(BUSY)); }
    else if let Some(error) = &draft.error { y = widgets::paragraph(c, t, f, y, error); }
    else { y = widgets::footnote(c, t, f, y, l.pick(crate::lang::legacy(["同名项目会保留。空文件创建后可从文件列表打开编辑。", "同名項目會保留。空檔案建立後可從檔案清單開啟編輯。", "Existing names are kept. Open the new empty file from Files to edit it."]))); }
    if !draft.busy {
        let block = widgets::list(c, t, f, y + t.m.dp(8.0), &[Row::new(l.pick(texts::common::CANCEL)), Row::new(l.pick(CREATE))]);
        out.extend(hits(&block.rows, &[Action::Back, Action::SubmitCreate]));
        y = block.bottom;
    }
    (y + t.m.dp(16.0), caret)
}
