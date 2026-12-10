//! Recovery adapters for the browser and one captured create request.

use anyhow::{Context, Result, ensure};
use skyward_files::{CreateKind, Ownership};
use skyward_net::browser::{Browser, Command};
use skyward_net::http::Servers;
use skyward_ui::app::{App, Effect};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

/// The actual effect queue formatter: browser payloads never reach Debug.
pub struct EffectLog<'a>(pub &'a Effect);
impl fmt::Debug for EffectLog<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Effect::Browser(_) => f.write_str("Browser([redacted])"),
            other => fmt::Debug::fmt(other, f),
        }
    }
}

#[derive(Default)]
pub struct BrowserRuntime {
    browser: Option<Browser>,
    accepting: bool,
    loading: bool,
}
impl BrowserRuntime {
    #[cfg(test)]
    pub fn started(&self) -> bool {
        self.browser.is_some()
    }

    pub fn dispatch(&mut self, app: &mut App, command: Command, servers: &Servers, allowed: bool) {
        let stopping = matches!(command, Command::Stop);
        if stopping {
            app.browser_stopped();
        }
        if !stopping && (!allowed || !app.screen().browser_family()) {
            self.stop(app);
            let mut snapshot = app.state.browser.clone();
            snapshot.loading = false;
            snapshot.error = Some(
                "Browser is offline. Enable WLAN permission and connect from WLAN settings.".into(),
            );
            app.set_browser(snapshot);
            return;
        }
        if self.browser.is_none() {
            // Back/Stop on an unopened reader have nothing to do. Only an
            // explicit address request constructs the sole I/O worker.
            if !matches!(command, Command::Navigate(_)) {
                return;
            }
            match Browser::new(servers.clone()) {
                Ok(browser) => self.browser = Some(browser),
                Err(_) => {
                    let mut snapshot = app.state.browser.clone();
                    snapshot.loading = false;
                    snapshot.error = Some("Browser worker did not start. Try again.".into());
                    app.set_browser(snapshot);
                    return;
                }
            }
        }
        self.accepting = !stopping;
        if let Some(browser) = &mut self.browser {
            let snapshot = browser.dispatch(command);
            self.loading = snapshot.loading;
            app.set_browser(snapshot);
        }
    }

    fn stop(&mut self, app: &mut App) {
        app.browser_stopped();
        if let Some(browser) = &mut self.browser {
            let snapshot = browser.dispatch(Command::Stop);
            app.set_browser(snapshot);
        }
        self.accepting = false;
        self.loading = false;
    }

    /// Also catches forced page replacements from callbacks, before polling.
    pub fn synchronize(&mut self, app: &mut App, allowed: bool) {
        if (!allowed || !app.screen().browser_family()) && self.accepting {
            self.stop(app);
        }
    }

    pub fn poll(&mut self, app: &mut App) {
        if let Some(browser) = &mut self.browser
            && let Some(snapshot) = browser.poll()
        {
            self.loading = snapshot.loading;
            app.set_browser(snapshot);
        }
    }

    /// Browser has bounded slots rather than a wake FD. Preserve the existing
    /// frame deadline, with a 50ms ceiling only while an I/O result is due.
    pub fn wait_timeout(&self, timeout: i32) -> i32 {
        if self.loading {
            if timeout < 0 { 50 } else { timeout.min(50) }
        } else {
            timeout
        }
    }
}

type Completion = (String, Result<skyward_files::Created, String>);
#[derive(Default)]
pub struct CreateRuntime {
    pending: Option<Receiver<Completion>>,
    into: Option<String>,
}
impl CreateRuntime {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn start(
        &mut self,
        into: PathBuf,
        name: String,
        kind: CreateKind,
        check: impl FnOnce(&Path) -> Result<Ownership> + Send + 'static,
    ) -> Result<()> {
        ensure!(!self.busy(), "a create operation is already in progress");
        let captured = into.to_string_lossy().into_owned();
        let (send, recv) = sync_channel(1);
        std::thread::Builder::new()
            .name("create-entry".into())
            .spawn(move || {
                let outcome = check(&into)
                    .and_then(|ownership| {
                        skyward_files::create_entry(&into, name.as_ref(), kind, ownership)
                    })
                    .map_err(|error| format!("{error:#}"));
                let _ = send.send((into.to_string_lossy().into_owned(), outcome));
            })
            .context("start create-entry worker")?;
        self.into = Some(captured);
        self.pending = Some(recv);
        Ok(())
    }

    pub fn poll(&mut self, app: &mut App, now: u64) -> Option<Vec<Effect>> {
        let recv = self.pending.as_ref()?;
        let completion = match recv.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => (
                self.into.clone().unwrap_or_default(),
                Err("Creation worker ended without a result. Inspect the directory; an empty entry may remain.".into()),
            ),
        };
        self.pending = None;
        self.into = None;
        Some(app.entry_created(completion.0, completion.1, now))
    }

    // The Android frame loop consumes this; host tests exercise the worker directly.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn wait_timeout(&self, timeout: i32) -> i32 {
        if self.busy() {
            if timeout < 0 { 50 } else { timeout.min(50) }
        } else {
            timeout
        }
    }
}

/// Apply to both the supplied path and its resolved identity. The filesystem
/// remains the final authority if mounts or permissions change after probing.
pub fn create_destination(into: &Path, storage_open: bool) -> Result<()> {
    ensure!(into.is_absolute(), "Choose an absolute directory");
    ensure!(
        !into.starts_with(skyward_ui::app::USB_DRIVE),
        "USB storage is read-only"
    );
    if into.starts_with("/data")
        || into.starts_with("/sdcard")
        || into.starts_with("/storage/emulated")
    {
        ensure!(
            storage_open,
            "Open the owner's internal storage before creating entries here"
        );
    }
    Ok(())
}

pub fn create_access(into: &Path, storage_open: bool) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    create_destination(into, storage_open)?;
    let real = std::fs::canonicalize(into).context("Find the creation directory")?;
    create_destination(&real, storage_open)?;
    let metadata = std::fs::metadata(&real)?;
    ensure!(metadata.is_dir(), "Creation destination is not a directory");
    ensure!(
        !metadata.permissions().readonly(),
        "Creation directory has no write permissions"
    );
    let name = std::ffi::CString::new(real.as_os_str().as_bytes())?;
    let mut fs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(name.as_ptr(), fs.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Read creation filesystem flags");
    }
    let fs = unsafe { fs.assume_init() };
    ensure!(
        fs.f_flag & libc::ST_RDONLY == 0,
        "Creation filesystem is read-only"
    );
    if unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Creation directory is not writable");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyward_ui::app::{CreateDraft, Screen};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn servers() -> Servers {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "runtime completion did not arrive"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn r11_runtime_browser_effect_poll_and_logical_exit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/?query=QUERY_SENTINEL",
            listener.local_addr().unwrap()
        );
        let (seen_tx, seen_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            assert!(stream.read(&mut buf).unwrap() > 0, "browser request was empty");
            seen_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let body = "<title>Runtime fixture</title><p>native body</p><a href='/next'>Next</a><form action='/'><input type='password' name='password'><input type='hidden' name='hidden' value='HIDDEN_SENTINEL'></form>";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        let mut app = App::new(Screen::Browser, 320, 640, 1.0);
        let mut runtime = BrowserRuntime::default();
        runtime.synchronize(&mut app, true);
        assert!(
            !runtime.started(),
            "opening does not start a worker or request"
        );
        runtime.dispatch(&mut app, Command::Navigate(url), &servers(), true);
        assert!(runtime.started());
        assert!(app.state.browser.loading);
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        runtime.dispatch(&mut app, Command::Stop, &servers(), true);
        let stopped = app.state.browser.generation;
        assert!(!app.state.browser.loading);
        release_tx.send(()).unwrap();
        server.join().unwrap();
        runtime.poll(&mut app);
        assert_eq!(app.state.browser.generation, stopped);
        assert!(
            app.state.browser.document.is_none(),
            "stopped reply never commits"
        );
        runtime.synchronize(&mut app, false);
        assert!(!app.state.browser.loading);
    }

    #[test]
    fn r11_runtime_browser_loads_then_stops_and_clears_passwords() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            assert!(stream.read(&mut buf).unwrap() > 0, "browser request was empty");
            let body = "<title>Runtime fixture</title><p>native body</p><a href='/next'>Next</a><form action='/'><input type='password' name='password'><input type='hidden' name='hidden' value='HIDDEN_SENTINEL'></form>";
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let mut app = App::new(Screen::Browser, 320, 640, 1.0);
        let mut runtime = BrowserRuntime::default();
        runtime.dispatch(&mut app, Command::Navigate(url), &servers(), true);
        until(|| {
            runtime.poll(&mut app);
            !app.state.browser.loading
        });
        assert_eq!(
            app.state.browser.document.as_ref().unwrap().title,
            "Runtime fixture"
        );
        assert!(
            app.state
                .browser
                .document
                .as_ref()
                .unwrap()
                .text
                .contains("native body")
        );
        assert_eq!(app.state.browser.document.as_ref().unwrap().links.len(), 1);
        assert_eq!(app.state.browser.document.as_ref().unwrap().forms.len(), 1);
        app.state.browser_values[0][0] = "PASSWORD_SENTINEL".into();
        app.state.browser_field = Some((0, 0));
        runtime.synchronize(&mut app, false);
        assert!(
            app.state.browser_values[0][0].is_empty(),
            "WLAN revocation clears typed passwords"
        );
        assert!(app.state.browser_field.is_none());
        assert!(runtime.started(), "Stop retains the sole worker for reuse");
        assert!(app.state.browser.document.is_some());
        server.join().unwrap();
    }

    #[test]
    fn r11_runtime_offline_never_constructs_worker_and_sanitizes_error() {
        let mut app = App::new(Screen::Browser, 320, 640, 1.0);
        let mut runtime = BrowserRuntime::default();
        runtime.dispatch(
            &mut app,
            Command::Navigate("https://example.test/?secret=QUERY_SENTINEL".into()),
            &servers(),
            false,
        );
        assert!(!runtime.started());
        assert!(!app.state.browser.loading);
        assert!(app.state.browser.error.is_some());
        assert!(
            !app.state
                .browser
                .error
                .as_ref()
                .unwrap()
                .contains("QUERY_SENTINEL")
        );
        assert_eq!(runtime.wait_timeout(-1), -1);
    }

    fn draft(app: &mut App, parent: &Path, name: &str) {
        app.state.files.path = parent.to_string_lossy().into_owned();
        app.state.create = Some(CreateDraft {
            into: app.state.files.path.clone(),
            kind: CreateKind::File,
            name: name.into(),
            busy: true,
            error: None,
        });
    }

    #[test]
    fn r11_runtime_create_real_empty_file_callback_and_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(Screen::CreateEntry, 320, 640, 1.0);
        draft(&mut app, dir.path(), "notes.txt");
        let mut worker = CreateRuntime::default();
        worker
            .start(
                dir.path().to_owned(),
                "notes.txt".into(),
                CreateKind::File,
                |_| Ok(Ownership::Kept),
            )
            .unwrap();
        assert!(worker.busy());
        assert!(
            worker
                .start(
                    dir.path().to_owned(),
                    "other".into(),
                    CreateKind::File,
                    |_| Ok(Ownership::Kept)
                )
                .is_err()
        );
        let mut effects = None;
        until(|| {
            effects = worker.poll(&mut app, 0);
            effects.is_some()
        });
        assert_eq!(
            effects.unwrap(),
            vec![Effect::ReadDir(dir.path().to_string_lossy().into_owned())]
        );
        assert!(app.state.create.is_none());
        assert_eq!(std::fs::read(dir.path().join("notes.txt")).unwrap(), b"");
        assert!(!dir.path().join("other").exists());
        assert!(!worker.busy());
        draft(&mut app, dir.path(), "notes.txt");
        worker
            .start(
                dir.path().to_owned(),
                "notes.txt".into(),
                CreateKind::File,
                |_| Ok(Ownership::Kept),
            )
            .unwrap();
        until(|| worker.poll(&mut app, 1).is_some());
        assert!(app.state.create.as_ref().unwrap().error.is_some());
        assert!(!app.state.create.as_ref().unwrap().busy);
        assert_eq!(app.state.create.as_ref().unwrap().name, "notes.txt");
    }

    #[test]
    fn r11_runtime_create_checks_before_mutation_and_retains_partial_context() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(Screen::CreateEntry, 320, 640, 1.0);
        draft(&mut app, dir.path(), "denied");
        let mut worker = CreateRuntime::default();
        worker
            .start(
                dir.path().to_owned(),
                "denied".into(),
                CreateKind::File,
                |_| anyhow::bail!("storage unavailable; entry may remain"),
            )
            .unwrap();
        until(|| worker.poll(&mut app, 0).is_some());
        assert!(!dir.path().join("denied").exists());
        assert!(
            app.state
                .create
                .as_ref()
                .unwrap()
                .error
                .as_ref()
                .unwrap()
                .contains("entry may remain")
        );
        assert!(create_destination(Path::new("/sdcard"), false).is_err());
        assert!(create_destination(Path::new("/data/media/0"), false).is_err());
        assert!(create_destination(Path::new(skyward_ui::app::USB_DRIVE), true).is_err());
        assert!(create_destination(Path::new("relative"), true).is_err());
        assert!(create_destination(dir.path(), false).is_ok());
    }

    #[test]
    fn r11_real_permission_probe_reports_readonly_and_missing_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        assert!(create_access(dir.path(), false).is_ok());
        assert!(create_access(&dir.path().join("missing"), true).is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(create_access(dir.path(), true).is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn r11_actual_effect_log_hides_url_form_and_old_secrets() {
        use skyward_ui::app::Secret;
        let effects = [
            Effect::Browser(Command::Navigate(
                "https://example.test/?QUERY_SENTINEL".into(),
            )),
            Effect::Browser(Command::Submit {
                form: 0,
                values: vec![
                    (0, "PASSWORD_SENTINEL".into()),
                    (1, "HIDDEN_SENTINEL".into()),
                ],
            }),
            Effect::Unlock {
                user: 0,
                code: Secret("UNLOCK_SENTINEL".into()),
            },
        ];
        for effect in effects {
            let line = format!("effect {:?}", EffectLog(&effect));
            for secret in [
                "QUERY_SENTINEL",
                "PASSWORD_SENTINEL",
                "HIDDEN_SENTINEL",
                "UNLOCK_SENTINEL",
                "https://",
            ] {
                assert!(!line.contains(secret), "sensitive effect content: {line}");
            }
        }
        assert_eq!(
            format!("{:?}", EffectLog(&Effect::ReadDir("/tmp".into()))),
            "ReadDir(\"/tmp\")"
        );
        // The Recovery has no log-facade logger; keep that existing no-output
        // behavior, without globally stripping other crates' diagnostic levels.
        assert_eq!(log::STATIC_MAX_LEVEL, log::LevelFilter::Trace);
        assert!(!log::log_enabled!(target: "ureq::run", log::Level::Trace));
        assert!(!log::log_enabled!(target: "ureq::run", log::Level::Debug));
    }
}
