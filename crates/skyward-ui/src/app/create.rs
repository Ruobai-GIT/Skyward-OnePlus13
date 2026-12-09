//! Creation drafts and the UI-only handoff to the runtime.
use super::*;
use std::path::Path;
pub use skyward_files::{CreateKind, Created};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateDraft {
    pub into: String,
    pub kind: CreateKind,
    pub name: String,
    pub busy: bool,
    pub error: Option<String>,
}

impl App {
    pub fn entry_created(&mut self, into: String, outcome: Result<Created, String>, now: u64) -> Vec<Effect> {
        let Some(draft) = self.state.create.as_ref().filter(|d| d.busy && d.into == into) else { return Vec::new(); };
        let expected = Path::new(&draft.into).join(&draft.name);
        let outcome = outcome.and_then(|made| {
            if made.path == expected && made.kind == draft.kind { Ok(made) }
            else { Err(self.state.lang.pick(crate::lang::legacy(["创建结果与请求不一致，请检查目录后再试", "建立結果與請求不一致，請檢查目錄後再試", "Creation result differs from the request. Inspect the directory before retrying"])).to_string()) }
        });
        match outcome {
            Ok(_) => {
                if self.screen() == Screen::CreateEntry { self.leave(true); }
                self.stack.retain(|(screen, ..)| *screen != Screen::CreateEntry);
                if self.stack.is_empty() { self.stack.push((Screen::Files, 0.0, Focus::Unset)); }
                self.state.create = None;
                self.settle_page();
                self.refresh();
                self.say(self.state.lang.pick(crate::lang::legacy(["已创建", "已建立", "Created"])), now);
            }
            Err(why) => {
                let draft = self.state.create.as_mut().expect("the matching draft remains");
                draft.busy = false;
                draft.error = Some(why);
                self.refresh();
            }
        }
        vec![Effect::ReadDir(into)]
    }

    pub(super) fn begin_create(&mut self, kind: CreateKind) -> Vec<Effect> {
        if self.state.create.as_ref().is_some_and(|d| d.busy) { return Vec::new(); }
        if self.screen() == Screen::CreateEntry {
            if let Some(draft) = &mut self.state.create { draft.kind = kind; }
        } else if self.screen() == Screen::Files {
            if self.state.selection.is_some() || self.state.clip.is_some()
                || !Path::new(&self.state.files.path).is_absolute()
                || Path::new(&self.state.files.path).starts_with(USB_DRIVE) { return Vec::new(); }
            self.state.create = Some(CreateDraft { into: self.state.files.path.clone(), kind, name: String::new(), busy: false, error: None });
            self.state.layer = Layer::Letters;
            self.open(Screen::CreateEntry);
        } else { return Vec::new(); }
        self.refresh();
        Vec::new()
    }

    pub(super) fn submit_create(&mut self) -> Vec<Effect> {
        if self.screen() != Screen::CreateEntry { return Vec::new(); }
        let l = self.state.lang;
        let Some(draft) = self.state.create.as_mut().filter(|d| !d.busy) else { return Vec::new(); };
        let invalid = match draft.name.as_str() {
            "" => Some(l.pick(texts::toast::ENTER_NAME).to_string()),
            "." | ".." => Some(l.pick(texts::toast::NAME_DOTS).to_string()),
            name if name.contains('/') => Some(l.pick(texts::toast::NAME_SLASH).to_string()),
            name if name.chars().any(char::is_control) => Some(l.pick(crate::lang::legacy(["名称中含控制字符，请删除后重试", "名稱中含控制字元，請刪除後重試", "Remove control characters from the name"])).to_string()),
            name if name.len() > 255 => Some(l.pick(crate::lang::legacy(["名称超过 255 字节，请缩短后重试", "名稱超過 255 位元組，請縮短後重試", "Shorten the name to at most 255 bytes"])).to_string()),
            name if self.state.files.path == draft.into && self.state.files.entries.as_ref().is_ok_and(|entries| entries.iter().any(|e| e.name == name)) => Some(texts::toast::name_taken(l, name)),
            _ => None,
        };
        if let Some(why) = invalid {
            draft.error = Some(why);
            self.refresh();
            return Vec::new();
        }
        draft.error = None;
        draft.busy = true;
        let fx = Effect::CreateEntry { into: draft.into.clone(), name: draft.name.clone(), kind: draft.kind };
        self.refresh();
        vec![fx]
    }

    pub(super) fn create_typed(&mut self, cap: Cap) -> Vec<Effect> {
        if self.screen() != Screen::CreateEntry || self.state.create.as_ref().is_none_or(|d| d.busy) { return Vec::new(); }
        if cap == Cap::Enter { return self.submit_create(); }
        let layer = self.state.layer;
        let draft = self.state.create.as_mut().expect("a create page has a draft");
        match cap {
            Cap::Char(ch) => {
                draft.name.push(if layer == Layer::Shifted { ch.to_ascii_uppercase() } else { ch });
                if layer == Layer::Shifted { self.state.layer = Layer::Letters; }
            }
            Cap::Space => draft.name.push(' '),
            Cap::Backspace => { draft.name.pop(); }
            Cap::Shift => self.state.layer = if layer == Layer::Shifted { Layer::Letters } else { Layer::Shifted },
            Cap::Show(layer) => self.state.layer = layer,
            Cap::Enter => unreachable!(),
        }
        draft.error = None;
        self.edits += 1;
        self.refresh();
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::testing::*;

    #[test]
    fn callback_keeps_failed_input_and_refreshes_original_then_opens_editor() {
        let (f, i) = (fonts(), info());
        let mut app = in_sdcard(&f, &i);
        let sort = app.state.file_sort;
        tap(&mut app, &f, &i, Action::BeginCreate(CreateKind::File));
        type_text(&mut app, &f, &i, "notes.txt");
        tap(&mut app, &f, &i, Action::Type(Cap::Enter));
        assert!(app.key(Key::Back, 0).is_empty());
        assert_eq!(app.screen(), Screen::CreateEntry, "busy I/O is not cancelled by back");
        let fx = app.entry_created("/other".into(), Err("late callback".into()), 0);
        assert!(fx.is_empty());
        assert_eq!(app.screen(), Screen::CreateEntry);
        assert!(app.state.create.as_ref().unwrap().busy);
        let partial = "notes.txt was created; empty entry may remain; inspect before retrying";
        assert_eq!(app.entry_created("/sdcard".into(), Err(partial.into()), 0), vec![Effect::ReadDir("/sdcard".into())]);
        let draft = app.state.create.as_ref().unwrap();
        assert_eq!(draft.name, "notes.txt");
        assert_eq!(draft.error.as_deref(), Some(partial));
        assert!(!draft.busy);
        assert_eq!(app.state.file_sort, sort);
        assert!(app.state.clip.is_none());
        let retry = tap(&mut app, &f, &i, Action::Type(Cap::Enter));
        assert_eq!(retry.len(), 1);
        let made = Created { path: "/sdcard/notes.txt".into(), kind: CreateKind::File };
        assert_eq!(app.entry_created("/sdcard".into(), Ok(made.clone()), 0), vec![Effect::ReadDir("/sdcard".into())]);
        assert_eq!(app.screen(), Screen::Files);
        assert!(app.state.create.is_none());
        assert!(app.entry_created("/sdcard".into(), Ok(made), 0).is_empty(), "duplicate completion is ignored");
        app.set_files("/sdcard".into(), Ok(vec![entry("notes.txt", FileKind::File)]), LISTED);
        assert_eq!(tap(&mut app, &f, &i, Action::OpenEntry(0)), vec![Effect::OpenText("/sdcard/notes.txt".into())]);
        app.text_opened(&f, "/sdcard/notes.txt".into(), Ok(Some(Vec::new())), 0);
        assert_eq!(app.screen(), Screen::Editor);
        assert_eq!(app.state.file_sort, sort);
    }

    #[test]
    fn cancel_and_invalid_names_have_no_create_effect() {
        let (f, i) = (fonts(), info());
        let mut app = in_sdcard(&f, &i);
        tap(&mut app, &f, &i, Action::BeginCreate(CreateKind::File));
        assert!(app.key(Key::Back, 0).is_empty());
        assert_eq!(app.screen(), Screen::Files);
        assert!(app.state.create.is_none());
        tap(&mut app, &f, &i, Action::BeginCreate(CreateKind::File));
        for name in ["", ".", "..", "a/b", "a\0b", "line\nname", &"x".repeat(256)] {
            app.state.create.as_mut().unwrap().name = name.into();
            assert!(app.act(Action::SubmitCreate, 0).is_empty(), "invalid name: {name:?}");
            let draft = app.state.create.as_ref().unwrap();
            assert_eq!(draft.name, name);
            assert!(!draft.busy);
            assert!(draft.error.is_some());
        }
        app.state.create.as_mut().unwrap().name = "a.zip".into();
        assert!(app.act(Action::SubmitCreate, 0).is_empty(), "listed duplicate offers no overwrite path");
        assert!(app.state.create.as_ref().unwrap().error.as_ref().unwrap().contains("a.zip"));
        app.state.create.as_mut().unwrap().name.clear();
        type_text(&mut app, &f, &i, ".hidden");
        let accepted = tap(&mut app, &f, &i, Action::Type(Cap::Enter));
        assert_eq!(accepted.len(), 1);
    }

    #[test]
    fn create_controls_capture_directory_and_submit_once() {
        let (f, i) = (fonts(), info());
        let mut app = in_sdcard(&f, &i);
        assert!(tap(&mut app, &f, &i, Action::BeginCreate(CreateKind::Folder)).is_empty());
        assert_eq!(app.screen(), Screen::CreateEntry);
        assert_eq!(app.state.create.as_ref().unwrap().into, "/sdcard");
        type_text(&mut app, &f, &i, "notes");
        assert_eq!(tap(&mut app, &f, &i, Action::Type(Cap::Enter)), vec![Effect::CreateEntry {
            into: "/sdcard".into(), name: "notes".into(), kind: CreateKind::Folder,
        }]);
        assert!(app.state.create.as_ref().unwrap().busy);
        assert!(app.act(Action::SubmitCreate, 0).is_empty());
        assert!(app.act(Action::BeginCreate(CreateKind::File), 0).is_empty());
        assert_eq!(app.state.create.as_ref().unwrap().name, "notes");
    }
}
