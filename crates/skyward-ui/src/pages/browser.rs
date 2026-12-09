//! Static documents presented through the Recovery's own widgets.
use super::*;
use skyward_net::browser::FieldKind;

pub const TITLE: Text = crate::lang::legacy(["浏览器", "瀏覽器", "Browser"]);
pub const CAPABILITY: Text = crate::lang::legacy([
    "静态文档：文字、链接与基础表单。暂不支持 JavaScript、完整 CSS、图片布局、下载、上传及复杂登录；不保存凭据。",
    "靜態文件：文字、連結與基本表單。暫不支援 JavaScript、完整 CSS、圖片配置、下載、上傳及複雜登入；不儲存憑證。",
    "Static documents: text, links and basic forms. JavaScript, full CSS, image layout, downloads, uploads and complex login are not supported. Credentials are not saved.",
]);
const ADDRESS: Text = crate::lang::legacy(["网址", "網址", "Address"]);
const GO: Text = crate::lang::legacy(["前往", "前往", "Go"]);
const DONE: Text = crate::lang::legacy(["完成", "完成", "Done"]);

pub fn render(cx: &Ctx) -> Frame {
    let mut measure = Canvas::band(cx.t.m.w, u32::MAX, 0..0, 0..0, cx.t.pal.bg);
    let bottom = content(&mut measure, cx, &mut Vec::new());
    let mut c = sheet(cx, fitted(cx.t, bottom), cx.t.pal.bg);
    let mut out = Vec::new();
    content(&mut c, cx, &mut out);
    Frame::new(cx.t, c, out, cx.state.lang.pick(TITLE), cx.t.m.content_top)
}

fn row(
    c: &mut Canvas,
    cx: &Ctx,
    top: f32,
    label: &str,
    value: Option<&str>,
    action: Option<Action>,
    out: &mut Vec<Hit>,
) -> f32 {
    let item = Row::new(label).trail(if action.is_some() {
        Trail::Arrow
    } else {
        Trail::None
    });
    let item = if let Some(value) = value {
        item.subtitle(value)
    } else {
        item
    };
    let list = widgets::list(c, cx.t, cx.f, top, &[item]);
    if let Some(action) = action {
        out.push(Hit {
            rect: list.rows[0],
            action,
        });
    }
    list.bottom
}

fn content(c: &mut Canvas, cx: &Ctx, out: &mut Vec<Hit>) -> f32 {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let m = &t.m;
    let b = &s.browser;
    let address = if b.address.is_empty() {
        "https://…"
    } else {
        &b.address
    };
    let mut y = row(
        c,
        cx,
        m.content_top,
        l.pick(ADDRESS),
        Some(address),
        Some(Action::Open(Screen::BrowserAddress)),
        out,
    ) + m.card_gap;
    let controls = [
        (
            crate::lang::legacy(["后退", "上一頁", "Back"]),
            b.can_back.then_some(Action::BrowserBack),
        ),
        (
            crate::lang::legacy(["前进", "下一頁", "Forward"]),
            b.can_forward.then_some(Action::BrowserForward),
        ),
        (
            crate::lang::legacy(["刷新", "重新整理", "Reload"]),
            (!b.address.is_empty()).then_some(Action::BrowserReload),
        ),
        (
            crate::lang::legacy(["停止", "停止", "Stop"]),
            b.loading.then_some(Action::BrowserStop),
        ),
    ];
    for (label, action) in controls {
        y = row(c, cx, y, l.pick(label), None, action, out);
    }
    y = widgets::footnote(c, t, f, y + m.card_gap, l.pick(CAPABILITY)) + m.card_gap;
    if b.loading {
        y = widgets::paragraph(
            c,
            t,
            f,
            y,
            l.pick(crate::lang::legacy([
                "正在读取…可立即停止或离开页面",
                "正在讀取…可立即停止或離開頁面",
                "Loading… Stop or leave this page at any time",
            ])),
        ) + m.card_gap;
    }
    if let Some(error) = &b.error {
        y = widgets::paragraph(c, t, f, y, error) + m.card_gap;
    }
    let Some(document) = &b.document else {
        return widgets::paragraph(
            c,
            t,
            f,
            y,
            l.pick(crate::lang::legacy([
                "输入网址开始浏览；网络由 WLAN 页面管理",
                "輸入網址開始瀏覽；網路由 Wi-Fi 頁面管理",
                "Enter an address to begin. Manage the network on the Wi-Fi page",
            ])),
        );
    };
    y = widgets::section(c, t, f, y, &document.title);
    y = widgets::footnote(c, t, f, y, &format!("HTTP {}", document.status));
    y = widgets::paragraph(c, t, f, y, &document.text) + m.card_gap;
    if document.truncated {
        y = widgets::footnote(
            c,
            t,
            f,
            y,
            l.pick(crate::lang::legacy([
                "文档内容已按显示上限截断",
                "文件內容已依顯示上限截斷",
                "Document content was truncated to the display limit",
            ])),
        ) + m.card_gap;
    }
    if !document.links.is_empty() {
        y = widgets::section(
            c,
            t,
            f,
            y,
            l.pick(crate::lang::legacy(["链接", "連結", "Links"])),
        );
        for (index, link) in document.links.iter().enumerate() {
            let label = if link.label.is_empty() {
                &link.url
            } else {
                &link.label
            };
            y = row(
                c,
                cx,
                y,
                label,
                Some(&link.url),
                (!b.loading).then_some(Action::BrowserLink(index)),
                out,
            );
        }
    }
    for (index, form) in document.forms.iter().enumerate() {
        y = widgets::section(
            c,
            t,
            f,
            y + m.card_gap,
            l.pick(crate::lang::legacy(["表单", "表單", "Form"])),
        );
        if let Some(why) = &form.unsupported {
            y = widgets::paragraph(c, t, f, y, why) + m.card_gap;
        }
        for (field, model) in form.fields.iter().enumerate() {
            if model.kind == FieldKind::Hidden {
                continue;
            }
            let value = s
                .browser_values
                .get(index)
                .and_then(|values| values.get(field))
                .map(String::as_str)
                .unwrap_or("");
            let shown = if model.kind == FieldKind::Password {
                "•".repeat(value.chars().count())
            } else {
                value.to_string()
            };
            let label = if model.label.is_empty() {
                &model.name
            } else {
                &model.label
            };
            let action = (!b.loading && form.unsupported.is_none())
                .then_some(Action::BrowserEditField { form: index, field });
            y = row(c, cx, y, label, Some(&shown), action, out);
        }
        let label = if form.submit_label.is_empty() {
            l.pick(crate::lang::legacy(["提交", "提交", "Submit"]))
        } else {
            &form.submit_label
        };
        y = row(
            c,
            cx,
            y,
            label,
            None,
            (!b.loading && form.unsupported.is_none()).then_some(Action::BrowserSubmit(index)),
            out,
        );
    }
    y
}

pub fn address(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let mut c = page(cx);
    let mut out = Vec::new();
    let top = t.m.content_top;
    let (y, caret) = widgets::text_field(&mut c, t, f, top, &s.browser_address);
    widgets::footnote(&mut c, t, f, y, "http:// · https://");
    keyboard_hits(&mut c, t, f, s, l.pick(GO), &mut out);
    Frame {
        caret: Some(caret),
        ..Frame::new(t, c, out, l.pick(ADDRESS), top)
    }
}

pub fn field(cx: &Ctx) -> Frame {
    let (t, f, s, l) = (cx.t, cx.f, cx.state, cx.state.lang);
    let mut c = page(cx);
    let mut out = Vec::new();
    let top = t.m.content_top;
    let selected = s.browser_field.and_then(|(form, field)| {
        let model = s
            .browser
            .document
            .as_ref()?
            .forms
            .get(form)?
            .fields
            .get(field)?;
        let value = s.browser_values.get(form)?.get(field)?;
        Some((model, value))
    });
    let caret = if let Some((model, value)) = selected {
        let y = widgets::section_first(
            &mut c,
            t,
            f,
            top,
            if model.label.is_empty() {
                &model.name
            } else {
                &model.label
            },
        );
        let shown = if model.kind == FieldKind::Password {
            "•".repeat(value.chars().count())
        } else {
            value.clone()
        };
        Some(widgets::text_field(&mut c, t, f, y, &shown).1)
    } else {
        widgets::paragraph(
            &mut c,
            t,
            f,
            top,
            l.pick(crate::lang::legacy([
                "此字段已过期，请返回文档重新选择",
                "此欄位已過期，請返回文件重新選擇",
                "This field has expired. Return to the document and select it again",
            ])),
        );
        None
    };
    keyboard_hits(&mut c, t, f, s, l.pick(DONE), &mut out);
    Frame {
        caret,
        ..Frame::new(t, c, out, l.pick(TITLE), top)
    }
}
