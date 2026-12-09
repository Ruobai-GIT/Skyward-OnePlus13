//! Browser interaction drafts; transport stays in skyward-net.
use super::*;
use skyward_net::browser::{BrowserState, Command, FieldKind};

const INPUT_LIMIT: usize = 4096;

/// Local empty snapshot: entering this page performs no request.
pub fn empty_browser() -> BrowserState {
    BrowserState {
        generation: 0,
        address: String::new(),
        loading: false,
        can_back: false,
        can_forward: false,
        document: None,
        error: None,
    }
}

impl App {
    /// Ignore obsolete runtime messages and preserve address typing during polling.
    pub fn set_browser(&mut self, snapshot: BrowserState) {
        if snapshot.generation < self.state.browser.generation || snapshot == self.state.browser {
            return;
        }
        let changed = snapshot.document != self.state.browser.document;
        let generation = snapshot.generation != self.state.browser.generation;
        let completed = self.state.browser.loading && !snapshot.loading;
        if changed || completed {
            self.state.browser_values = snapshot
                .document
                .as_ref()
                .map(|d| {
                    d.forms
                        .iter()
                        .map(|form| {
                            form.fields
                                .iter()
                                .map(|field| {
                                    if field.kind == FieldKind::Password {
                                        String::new()
                                    } else {
                                        field.value.clone()
                                    }
                                })
                                .collect()
                        })
                        .collect()
                })
                .unwrap_or_default();
        } else if generation {
            self.browser_clear_passwords();
        }
        if generation || changed {
            self.state.browser_field = None;
            self.drag = Drag::Idle;
            self.drop_button();
            self.state.held = None;
        }
        if self.screen() != Screen::BrowserAddress {
            self.state.browser_address = snapshot.address.clone();
        }
        self.state.browser = snapshot;
        self.refresh();
    }

    pub(super) fn browser_enter_address(&mut self) {
        self.state.browser_address = self.state.browser.address.clone();
        self.state.layer = Layer::Letters;
    }

    /// Called before leaving the browser family, and when cancelling a field.
    pub(super) fn browser_clear_passwords(&mut self) {
        if let Some(document) = &self.state.browser.document {
            for (form, values) in document.forms.iter().zip(&mut self.state.browser_values) {
                for (field, value) in form.fields.iter().zip(values) {
                    if field.kind == FieldKind::Password {
                        value.clear();
                    }
                }
            }
        }
    }

    pub(super) fn browser_cancel_field(&mut self) {
        self.browser_clear_passwords();
        self.state.browser_field = None;
        self.refresh();
    }

    fn browser_close_input(&mut self) {
        if matches!(self.screen(), Screen::BrowserAddress | Screen::BrowserField) {
            self.leave(true);
            self.stack.pop();
            self.settle_page();
        }
        self.state.browser_field = None;
        self.refresh();
    }

    pub(super) fn browser_action(&mut self, action: Action) -> Vec<Effect> {
        let screen = self.screen();
        if !matches!(
            screen,
            Screen::Browser | Screen::BrowserAddress | Screen::BrowserField
        ) {
            return Vec::new();
        }
        let command = match action {
            Action::BrowserGo if screen == Screen::BrowserAddress => {
                let address = self.state.browser_address.clone();
                self.browser_close_input();
                Command::Navigate(address)
            }
            Action::BrowserBack if screen == Screen::Browser && self.state.browser.can_back => {
                Command::Back
            }
            Action::BrowserForward
                if screen == Screen::Browser && self.state.browser.can_forward =>
            {
                Command::Forward
            }
            Action::BrowserReload
                if screen == Screen::Browser && !self.state.browser.address.is_empty() =>
            {
                Command::Reload
            }
            Action::BrowserStop if screen == Screen::Browser && self.state.browser.loading => {
                Command::Stop
            }
            Action::BrowserLink(index)
                if screen == Screen::Browser && !self.state.browser.loading =>
            {
                if !self
                    .state
                    .browser
                    .document
                    .as_ref()
                    .is_some_and(|d| index < d.links.len())
                {
                    return Vec::new();
                }
                Command::Follow(index)
            }
            Action::BrowserForm(form)
                if screen == Screen::Browser && !self.state.browser.loading =>
            {
                let first = self
                    .state
                    .browser
                    .document
                    .as_ref()
                    .and_then(|d| d.forms.get(form))
                    .filter(|form| form.unsupported.is_none())
                    .and_then(|form| {
                        form.fields
                            .iter()
                            .position(|field| field.kind != FieldKind::Hidden)
                    });
                return match first {
                    Some(field) => self.browser_action(Action::BrowserEditField { form, field }),
                    None => Vec::new(),
                };
            }
            Action::BrowserEditField { form, field }
                if screen == Screen::Browser && !self.state.browser.loading =>
            {
                let editable = self
                    .state
                    .browser
                    .document
                    .as_ref()
                    .and_then(|d| d.forms.get(form))
                    .filter(|f| f.unsupported.is_none())
                    .and_then(|f| f.fields.get(field))
                    .is_some_and(|f| f.kind != FieldKind::Hidden);
                if editable
                    && self
                        .state
                        .browser_values
                        .get(form)
                        .and_then(|v| v.get(field))
                        .is_some()
                {
                    self.state.browser_field = Some((form, field));
                    self.state.layer = Layer::Letters;
                    self.open(Screen::BrowserField);
                }
                return Vec::new();
            }
            Action::BrowserSubmit(form)
                if screen == Screen::Browser && !self.state.browser.loading =>
            {
                let Some(model) = self
                    .state
                    .browser
                    .document
                    .as_ref()
                    .and_then(|d| d.forms.get(form))
                    .filter(|f| f.unsupported.is_none())
                else {
                    return Vec::new();
                };
                let Some(values) = self
                    .state
                    .browser_values
                    .get(form)
                    .filter(|v| v.len() == model.fields.len())
                else {
                    return Vec::new();
                };
                let values = model
                    .fields
                    .iter()
                    .zip(values)
                    .enumerate()
                    .filter(|(_, (f, _))| f.kind != FieldKind::Hidden)
                    .map(|(index, (_, value))| (index, value.clone()))
                    .collect();
                Command::Submit { form, values }
            }
            _ => return Vec::new(),
        };
        self.browser_clear_passwords();
        vec![Effect::Browser(command)]
    }

    pub(super) fn browser_typed(&mut self, cap: Cap) -> Vec<Effect> {
        if !matches!(self.screen(), Screen::BrowserAddress | Screen::BrowserField) {
            return Vec::new();
        }
        if cap == Cap::Enter {
            if self.screen() == Screen::BrowserAddress {
                return self.browser_action(Action::BrowserGo);
            }
            self.browser_close_input();
            return Vec::new();
        }
        let layer = self.state.layer;
        match cap {
            Cap::Shift => {
                self.state.layer = if layer == Layer::Shifted {
                    Layer::Letters
                } else {
                    Layer::Shifted
                }
            }
            Cap::Show(shown) => self.state.layer = shown,
            _ => {
                let text = if self.screen() == Screen::BrowserAddress {
                    Some(&mut self.state.browser_address)
                } else {
                    self.state.browser_field.and_then(|(form, field)| {
                        self.state.browser_values.get_mut(form)?.get_mut(field)
                    })
                };
                if let Some(text) = text {
                    match cap {
                        Cap::Backspace => {
                            text.pop();
                        }
                        Cap::Char(ch)
                            if !ch.is_control() && text.len() + ch.len_utf8() <= INPUT_LIMIT =>
                        {
                            text.push(if layer == Layer::Shifted {
                                ch.to_ascii_uppercase()
                            } else {
                                ch
                            });
                            if layer == Layer::Shifted {
                                self.state.layer = Layer::Letters;
                            }
                        }
                        Cap::Space if text.len() < INPUT_LIMIT => text.push(' '),
                        _ => {}
                    }
                }
            }
        }
        self.refresh();
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::testing::*;

    use skyward_net::browser::{Document, Form, FormField, Link, Method};

    fn loaded() -> BrowserState {
        BrowserState {
            generation: 1,
            address: "https://example.test/".into(),
            loading: false,
            can_back: true,
            can_forward: true,
            error: None,
            document: Some(Document {
                url: "https://example.test/".into(),
                title: "Document".into(),
                text: "Readable document body".into(),
                status: 404,
                truncated: false,
                links: vec![Link {
                    label: "Next".into(),
                    url: "https://example.test/next".into(),
                }],
                forms: vec![Form {
                    action: "https://example.test/form".into(),
                    method: Method::Post,
                    fields: vec![
                        FormField {
                            name: "q".into(),
                            label: "Query".into(),
                            value: "start".into(),
                            kind: FieldKind::Text,
                        },
                        FormField {
                            name: "pass".into(),
                            label: "Password".into(),
                            value: "".into(),
                            kind: FieldKind::Password,
                        },
                        FormField {
                            name: "token".into(),
                            label: "".into(),
                            value: "hidden".into(),
                            kind: FieldKind::Hidden,
                        },
                    ],
                    submit_label: "Send".into(),
                    unsupported: None,
                }],
            }),
        }
    }

    fn browser_fx(fx: Vec<Effect>) -> Vec<Effect> {
        fx.into_iter()
            .filter(|e| matches!(e, Effect::Browser(_)))
            .collect()
    }

    #[test]
    fn browser_native_frame_offers_only_document_actions() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        app.set_browser(loaded());
        let frame = app.frame(&f, &i);
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == Action::BrowserLink(0))
        );
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == Action::BrowserEditField { form: 0, field: 1 })
        );
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == Action::BrowserSubmit(0))
        );
        assert!(
            frame
                .hits
                .iter()
                .all(|h| !matches!(h.action, Action::BrowserEditField { field: 2, .. }))
        );
        assert!(frame.hits.iter().all(|h| matches!(
            h.action,
            Action::Open(Screen::BrowserAddress)
                | Action::BrowserLink(_)
                | Action::BrowserEditField { .. }
                | Action::BrowserSubmit(_)
                | Action::BrowserBack
                | Action::BrowserForward
                | Action::BrowserReload
                | Action::BrowserStop
        )));
    }

    #[test]
    fn browser_form_edits_submit_explicitly_and_clear_password() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        app.set_browser(loaded());
        // Use the public touch seam after scrolling the selected native control into view.
        let rect = app
            .frame(&f, &i)
            .hits
            .iter()
            .find(|h| h.action == Action::BrowserEditField { form: 0, field: 1 })
            .unwrap()
            .rect;
        app.top_mut().1 = (rect.y - app.theme().m.content_top).max(0.0);
        tap(
            &mut app,
            &f,
            &i,
            Action::BrowserEditField { form: 0, field: 1 },
        );
        assert_eq!(app.screen(), Screen::BrowserField);
        type_text(&mut app, &f, &i, "secret");
        assert!(browser_fx(tap(&mut app, &f, &i, Action::Type(Cap::Enter))).is_empty());
        assert_eq!(app.screen(), Screen::Browser);
        let rect = app
            .frame(&f, &i)
            .hits
            .iter()
            .find(|h| h.action == Action::BrowserSubmit(0))
            .unwrap()
            .rect;
        app.top_mut().1 = (rect.y - app.theme().m.content_top).max(0.0);
        assert_eq!(
            browser_fx(tap(&mut app, &f, &i, Action::BrowserSubmit(0))),
            vec![Effect::Browser(Command::Submit {
                form: 0,
                values: vec![(0, "start".into()), (1, "secret".into())]
            })]
        );
        assert!(app.state.browser_values[0][1].is_empty());
    }

    #[test]
    fn browser_snapshot_invalidates_old_touch_and_retains_typed_address() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        app.set_browser(loaded());
        let rect = app
            .frame(&f, &i)
            .hits
            .iter()
            .find(|h| h.action == Action::BrowserLink(0))
            .unwrap()
            .rect;
        app.top_mut().1 = (rect.y - app.theme().m.content_top).max(0.0);
        let (x, y) = spot(&mut app, &f, &i, Action::BrowserLink(0));
        app.touch(Touch::Down(x, y), &f, 100);
        let mut next = loaded();
        next.generation = 2;
        next.document.as_mut().unwrap().links[0].label = "Changed".into();
        app.set_browser(next.clone());
        assert!(browser_fx(app.touch(Touch::Up, &f, 110)).is_empty());
        app.set_browser(loaded());
        assert_eq!(app.state.browser.generation, 2);
        app.top_mut().1 = 0.0;
        tap(&mut app, &f, &i, Action::Open(Screen::BrowserAddress));
        type_text(&mut app, &f, &i, "x");
        let draft = app.state.browser_address.clone();
        next.loading = true;
        app.set_browser(next);
        assert_eq!(app.state.browser_address, draft);
    }

    #[test]
    fn browser_narrow_long_document_keeps_native_targets_in_bounds() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, 320, 640, 1.0);
        let mut state = loaded();
        state.address = format!("https://example.test/{}", "a".repeat(4000));
        state.document.as_mut().unwrap().text =
            "Readable text with wrapping and line breaks.\n".repeat(1000);
        app.set_browser(state);
        let frame = app.frame(&f, &i);
        assert_eq!(frame.canvas.w, 320);
        assert!(
            frame.canvas.data.len() <= 320 * 640 * 4,
            "only the visible pixel band is retained"
        );
        assert!(
            frame
                .hits
                .iter()
                .all(|h| h.rect.x >= 0.0 && h.rect.x + h.rect.w <= 320.01)
        );
        assert!(
            frame
                .hits
                .iter()
                .any(|h| h.action == Action::BrowserSubmit(0))
        );
    }

    #[test]
    fn browser_password_pixels_do_not_reveal_same_length_draft() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, 320, 640, 1.0);
        app.set_browser(loaded());
        app.state.browser_values[0][1] = "secret".into();
        let t = app.theme();
        let first = pages::render(
            Screen::Browser,
            &Ctx {
                t: &t,
                f: &f,
                info: &i,
                state: &app.state,
                term: None,
                band: None,
                now: 0,
                wallpaper: None,
            },
        );
        app.state.browser_values[0][1] = "xxxxxx".into();
        let second = pages::render(
            Screen::Browser,
            &Ctx {
                t: &t,
                f: &f,
                info: &i,
                state: &app.state,
                term: None,
                band: None,
                now: 0,
                wallpaper: None,
            },
        );
        assert_eq!(first.canvas.data, second.canvas.data);
    }

    #[test]
    fn browser_history_reload_and_stop_are_distinct_controls() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        app.set_browser(loaded());
        for (action, command) in [
            (Action::BrowserBack, Command::Back),
            (Action::BrowserForward, Command::Forward),
            (Action::BrowserReload, Command::Reload),
        ] {
            assert_eq!(
                browser_fx(tap(&mut app, &f, &i, action)),
                vec![Effect::Browser(command)]
            );
        }
        let mut state = loaded();
        state.generation = 2;
        state.loading = true;
        app.set_browser(state);
        assert_eq!(
            browser_fx(tap(&mut app, &f, &i, Action::BrowserStop)),
            vec![Effect::Browser(Command::Stop)]
        );
        assert!(
            !app.frame(&f, &i)
                .hits
                .iter()
                .any(|h| matches!(h.action, Action::BrowserLink(_) | Action::BrowserSubmit(_)))
        );
    }

    #[test]
    fn browser_unsupported_form_has_no_submission_or_edit_hits() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        let mut state = loaded();
        state.document.as_mut().unwrap().forms[0].unsupported = Some("Unsupported enctype".into());
        app.set_browser(state);
        assert!(!app.frame(&f, &i).hits.iter().any(|h| matches!(
            h.action,
            Action::BrowserSubmit(_) | Action::BrowserEditField { .. }
        )));
    }

    #[test]
    fn browser_native_back_cancels_password_edit_and_volume_keys_open_address() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        app.set_browser(loaded());
        app.frame(&f, &i);
        // A root page has no global back target; first focus is the address row.
        press(&mut app, Key::VolumeDown, 0);
        press(&mut app, Key::Power, 0);
        assert_eq!(app.screen(), Screen::BrowserAddress);
        press(&mut app, Key::Back, 0);
        assert_eq!(app.screen(), Screen::Browser);
        let rect = app
            .frame(&f, &i)
            .hits
            .iter()
            .find(|h| h.action == Action::BrowserEditField { form: 0, field: 1 })
            .unwrap()
            .rect;
        app.top_mut().1 = (rect.y - app.theme().m.content_top).max(0.0);
        tap(
            &mut app,
            &f,
            &i,
            Action::BrowserEditField { form: 0, field: 1 },
        );
        type_text(&mut app, &f, &i, "secret");
        press(&mut app, Key::Back, 0);
        assert_eq!(app.screen(), Screen::Browser);
        assert!(app.state.browser_values[0][1].is_empty());
    }

    #[test]
    fn browser_address_keyboard_sends_one_navigation() {
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Browser, W, H, PPD);
        assert!(tap(&mut app, &f, &i, Action::Open(Screen::BrowserAddress)).is_empty());
        type_text(&mut app, &f, &i, "example");
        let fx = tap(&mut app, &f, &i, Action::Type(Cap::Enter));
        assert_eq!(
            fx.iter()
                .filter(|e| matches!(e, Effect::Browser(_)))
                .collect::<Vec<_>>(),
            vec![&Effect::Browser(Command::Navigate("example".into()))]
        );
        assert_eq!(app.screen(), Screen::Browser);
    }
}
