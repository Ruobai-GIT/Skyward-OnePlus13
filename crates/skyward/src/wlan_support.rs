//! WLAN-only setup and diagnostics. Nothing here runs until the independent
//! experimental gate and the normal UI switch both permit a manual start.
use anyhow::{Context, Result, ensure};
use skyward_config::{Wlan, Write as Setting};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
#[cfg(target_os = "android")]
use std::time::Instant;

/// Replacing a manual power request invalidates the previous start immediately,
/// even while its worker is waiting for asynchronous firmware or a socket.
#[derive(Clone, Default)]
pub(crate) struct PowerRequests(Arc<AtomicU64>);

#[derive(Clone)]
pub(crate) struct StartRequest {
    source: Arc<AtomicU64>,
    id: u64,
}

impl PowerRequests {
    pub(crate) fn replace(&self) -> StartRequest {
        let id = self.0.fetch_add(1, Ordering::AcqRel) + 1;
        StartRequest {
            source: self.0.clone(),
            id,
        }
    }

    pub(crate) fn latest(&self) -> StartRequest {
        StartRequest {
            source: self.0.clone(),
            id: self.0.load(Ordering::Acquire),
        }
    }
}

impl StartRequest {
    pub(crate) fn current(&self) -> bool {
        self.source.load(Ordering::Acquire) == self.id
    }
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            self.current(),
            "WLAN startup cancelled by a newer power request"
        );
        Ok(())
    }
}

/// Admission and cancellation for one asynchronous DHCP or reach result. The
/// worker and detached operation share the flag, and finish consumes admission.
#[derive(Default)]
pub(crate) struct Pending {
    active: Option<(u64, Arc<AtomicBool>)>,
}

static NEXT_RESULT: AtomicU64 = AtomicU64::new(1);

impl Pending {
    pub(crate) fn begin(&mut self) -> (u64, Arc<AtomicBool>) {
        self.cancel();
        let n = NEXT_RESULT.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        self.active = Some((n, stop.clone()));
        (n, stop)
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn finish(&mut self, n: u64) -> bool {
        if self
            .active
            .as_ref()
            .is_none_or(|(m, stop)| *m != n || stop.load(Ordering::Acquire))
        {
            return false;
        }
        self.active = None;
        true
    }

    pub(crate) fn cancel(&mut self) {
        if let Some((_, stop)) = self.active.take() {
            stop.store(true, Ordering::Release);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The driver's asynchronous work is observed with the same clock in recovery
/// and in host replay tests; tests advance time without waiting on hardware.
pub(crate) trait DriverClock {
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, duration: Duration);
}

#[cfg(target_os = "android")]
pub(crate) struct WallClock(Instant);

#[cfg(target_os = "android")]
impl WallClock {
    pub(crate) fn start() -> Self {
        Self(Instant::now())
    }
}

#[cfg(target_os = "android")]
impl DriverClock for WallClock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// The production driver wait, with filesystem and time supplied at its seam.
pub(crate) fn wait_driver_at(
    cfg: &Wlan,
    net: &Path,
    rfkill: &Path,
    request: &StartRequest,
    clock: &mut impl DriverClock,
    up: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    let began = clock.elapsed();
    let until = began + Duration::from_millis(cfg.interface_wait_ms);
    let mut progress = began + Duration::from_secs(5);
    diagnostic(&format!(
        "WLAN driver wait: interface={} budget_ms={}",
        cfg.interface, cfg.interface_wait_ms
    ));
    loop {
        request.check()?;
        if cfg.unblock {
            let released = match unblock_at(rfkill) {
                Ok(n) => n,
                // A class not published yet is just as asynchronous as a node
                // published later. Permission and write errors stay visible.
                Err(e)
                    if e.downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                {
                    0
                }
                Err(e) => return Err(e),
            };
            if released != 0 {
                diagnostic(&format!(
                    "WLAN rfkill: released={released} elapsed_ms={}",
                    (clock.elapsed() - began).as_millis()
                ));
            }
        }
        if net.exists() {
            request.check()?;
            match up() {
                Ok(()) => {
                    request.check()?;
                    diagnostic(&format!(
                        "WLAN interface ready: interface={} elapsed_ms={}",
                        cfg.interface,
                        (clock.elapsed() - began).as_millis()
                    ));
                    return Ok(());
                }
                // sysfs can publish wlan0 before the driver's ioctl handler
                // answers. Only this typed errno is a readiness race; the
                // wait below shares the node's original deadline.
                Err(error)
                    if error.downcast_ref::<io::Error>()
                        .is_some_and(|error| error.raw_os_error() == Some(libc::ENODEV)) => {}
                Err(error) => return Err(error),
            }
        }
        let now = clock.elapsed();
        ensure!(
            now < until,
            "the driver made no {} in {} ms",
            cfg.interface,
            cfg.interface_wait_ms
        );
        if now >= progress {
            diagnostic(&format!(
                "WLAN interface pending: interface={} elapsed_ms={} remaining_ms={}",
                cfg.interface,
                (now - began).as_millis(),
                (until - now).as_millis()
            ));
            progress = now + Duration::from_secs(5);
        }
        clock.sleep(Duration::from_millis(100).min(until - now));
    }
}

fn diagnostic(message: &str) {
    #[cfg(target_os = "android")]
    let _ = skyward_sys::kmsg(message);
    #[cfg(not(target_os = "android"))]
    eprintln!("{message}");
}

pub(crate) const LOG_LIMIT: usize = 256 * 1024;
const TRUNCATED: &[u8] = b"\n[WIFI_EXPERIMENTAL: output limit reached; remaining output drained]\n";

/// Preserve configured order and append WLAN-specific roots, without changing
/// the source mapping or loader used by key services.
pub(crate) fn module_dirs(cfg: &Wlan, sources: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::<PathBuf>::new();
    for candidate in sources
        .iter()
        .map(PathBuf::as_path)
        .chain(cfg.module_dirs.iter().map(Path::new))
    {
        // The generic source list may contain partitions absent from recovery.
        // Existing directories are canonicalized and de-duplicated before the
        // strict planner sees them; nested module files remain discoverable.
        if !candidate.is_dir() {
            continue;
        }
        let canonical = std::fs::canonicalize(candidate)
            .with_context(|| format!("resolve WLAN module root {}", candidate.display()))?;
        if dirs.iter().any(|prior| prior == &canonical) {
            continue;
        }
        if let Some(prior) = dirs
            .iter()
            .find(|prior| canonical.starts_with(prior.as_path()) || prior.starts_with(&canonical))
        {
            ensure!(
                false,
                "overlapping WLAN module roots are unsupported: {} and {}",
                prior.display(),
                canonical.display()
            );
        }
        dirs.push(canonical);
    }
    Ok(dirs)
}

/// Recovery system libraries stay first; a VNDK bundle follows the explicit
/// list. Duplicate directories do not acquire a second search position.
pub(crate) fn libraries(cfg: &Wlan, bundle: Option<&Path>) -> String {
    let mut paths = cfg.libraries.clone();
    if let Some(bundle) = bundle {
        let path = bundle.to_string_lossy().into_owned();
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths.join(":")
}

/// Only WLAN soft blocks are changed, never Bluetooth/WWAN or hard blocks.
/// Each failure identifies its actual node instead of being silently ignored.
pub(crate) fn unblock_at(root: &Path) -> Result<usize> {
    let mut released = 0;
    let mut entries = fs::read_dir(root)
        .with_context(|| format!("read WLAN rfkill entries at {}", root.display()))?
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let node = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("rfkill") {
            continue;
        }
        let kind = fs::read_to_string(node.join("type"))
            .with_context(|| format!("read rfkill type at {}", node.display()))?;
        if kind.trim() != "wlan" {
            continue;
        }
        let soft = node.join("soft");
        let value = fs::read_to_string(&soft)
            .with_context(|| format!("read WLAN soft block {}", soft.display()))?;
        if value.trim() == "0" {
            continue;
        }
        fs::write(&soft, "0")
            .with_context(|| format!("release WLAN soft block {}", soft.display()))?;
        released += 1;
    }
    Ok(released)
}

/// Remote processors already running are not restarted. All such preparation
/// is tied to WLAN activation, not recovery boot or the secure service chain.
pub(crate) fn prepare(settings: &[Setting]) -> Result<()> {
    for setting in settings {
        if setting.value == "start"
            && fs::read_to_string(&setting.path)
                .is_ok_and(|value| matches!(value.trim(), "running" | "start"))
        {
            continue;
        }
        fs::write(&setting.path, &setting.value).with_context(|| {
            format!(
                "WLAN preparation: write {} to {}",
                setting.value, setting.path
            )
        })?;
    }
    Ok(())
}

/// Own the pipe readers alongside the child. Dropping cancels and joins them;
/// a hung child or inherited pipe never holds a reader's destructor forever.
pub(crate) struct ProcessLogs {
    stop: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
}

impl ProcessLogs {
    /// Each launch replaces two private RAM logs, each capped at LOG_LIMIT.
    /// Output past the cap is drained so logging cannot block the supplicant.
    pub(crate) fn spawn(command: &mut Command, home: &Path) -> Result<(Child, Self)> {
        fs::create_dir_all(home).with_context(|| format!("make {}", home.display()))?;
        let open = |name| {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(home.join(name))
                .with_context(|| format!("open supplicant {name}"))
        };
        let stdout = open("stdout.log")?;
        let stderr = open("stderr.log")?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .context("start wpa_supplicant with diagnostic pipes")?;
        let mut logs = Self {
            stop: Arc::new(AtomicBool::new(false)),
            readers: Vec::new(),
        };
        let capture = (|| -> Result<()> {
            logs.reader(
                child.stdout.take().context("capture supplicant stdout")?,
                stdout,
                "stdout",
            )?;
            logs.reader(
                child.stderr.take().context("capture supplicant stderr")?,
                stderr,
                "stderr",
            )?;
            Ok(())
        })();
        if let Err(error) = capture {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((child, logs))
    }

    fn reader<R: Read + AsRawFd + Send + 'static>(
        &mut self,
        mut pipe: R,
        mut file: File,
        name: &'static str,
    ) -> Result<()> {
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        ensure!(
            flags >= 0,
            "read supplicant {name} pipe flags: {}",
            io::Error::last_os_error()
        );
        ensure!(
            unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
            "set supplicant {name} pipe nonblocking: {}",
            io::Error::last_os_error()
        );
        let stop = self.stop.clone();
        self.readers.push(
            thread::Builder::new()
                .name(format!("wlan-{name}"))
                .spawn(move || {
                    if let Err(error) = drain(&mut pipe, &mut file, &stop) {
                        eprintln!("WLAN {name} diagnostic capture: {error}");
                    }
                })
                .context("start bounded supplicant log reader")?,
        );
        Ok(())
    }
}

impl Drop for ProcessLogs {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for reader in self.readers.drain(..) {
            if reader.join().is_err() {
                eprintln!("WLAN diagnostic reader ended unexpectedly");
            }
        }
    }
}

fn drain(pipe: &mut impl Read, file: &mut impl Write, stop: &AtomicBool) -> io::Result<()> {
    let mut buffer = [0; 4096];
    let budget = LOG_LIMIT - TRUNCATED.len();
    let mut kept = 0;
    let mut capped = false;
    let mut stop_deadline = None;
    loop {
        if stop.load(Ordering::Acquire) {
            stop_deadline
                .get_or_insert_with(|| std::time::Instant::now() + Duration::from_millis(200));
        }
        if stop_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return file.flush();
        }
        match pipe.read(&mut buffer) {
            Ok(0) => return file.flush(),
            Ok(count) => {
                let take = count.min(budget - kept);
                file.write_all(&buffer[..take])?;
                kept += take;
                if take < count && !capped {
                    file.write_all(TRUNCATED)?;
                    capped = true;
                }
                // Once the owner has waited for the child, keep reading any
                // bytes already buffered rather than dropping the first tail
                // chunk. The cap bounds storage; EAGAIN bounds the drain.
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if stop_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                    return file.flush();
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compile the actual Android-only command/report methods with the real
    /// host worker transport. Driver/network IO alone use the replay adapter.
    #[test]
    fn power_reports_follow_commands_through_the_worker() {
        fn method<'a>(source: &'a str, signature: &str) -> &'a str {
            let from = source.find(&format!("    {signature}(")).unwrap();
            let to = source[from..].find("\n    }").unwrap() + from + 6;
            &source[from..to]
        }
        fn declaration<'a>(source: &'a str, signature: &str) -> &'a str {
            let from = source.find(&format!("{signature} {{")).unwrap();
            let to = source[from..].find("\n}").unwrap() + from + 2;
            &source[from..to]
        }
        let source = include_str!("wlan.rs");
        let support = include_str!("wlan_support.rs");
        let first = support
            .find("/// Replacing a manual power request")
            .unwrap();
        let last = support.find("/// Admission and cancellation").unwrap();
        let transport = include_str!("../../skyward-sys/src/worker.rs")
            .split("\n#[cfg(test)]")
            .next()
            .unwrap()
            .replace(
                "use anyhow::{Context, Result};",
                "use crate::{libc, Context, Result};",
            );
        let mut replay = include_str!("../tests/fixtures/wlan-report-replay.rs").to_owned();
        for (marker, fragment) in [
            ("START_REQUESTS", &support[first..last]),
            ("WORKER_TRANSPORT", transport.as_str()),
            (
                "COMMAND_DECLARATION",
                declaration(source, "pub enum Command"),
            ),
            ("REPORT_DECLARATION", declaration(source, "enum Report")),
            (
                "WORKER_DECLARATION",
                declaration(source, "pub struct Worker"),
            ),
            ("STATION_DECLARATION", declaration(source, "struct Station")),
            ("WORKER_START", method(source, "pub fn start")),
            ("WORKER_SEND", method(source, "pub fn send")),
            ("WORKER_FD", method(source, "pub fn fd")),
            ("WORKER_TOLD", method(source, "pub fn told")),
            ("WORKER_DROP", method(source, "fn drop")),
            ("STATION_RUN", method(source, "fn run")),
            ("STATION_COMMAND", method(source, "fn command")),
            ("STATION_ON", method(source, "fn on")),
            ("STATION_OFF", method(source, "fn off")),
            (
                "STATION_REPORT",
                if source.contains("    fn report(") {
                    method(source, "fn report")
                } else {
                    ""
                },
            ),
        ] {
            assert_eq!(replay.matches(marker).count(), 1, "replay marker {marker}");
            replay = replay.replace(marker, fragment);
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("reports.rs");
        let binary = dir.path().join("reports");
        fs::write(&file, replay).unwrap();
        let compiled = Command::new("rustc")
            .arg("--edition=2024")
            .arg("--test")
            .arg(&file)
            .arg("-o")
            .arg(&binary)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "production report replay compilation failed:\n{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let result = Command::new(&binary).arg("--nocapture").output().unwrap();
        assert!(
            result.status.success(),
            "production command/report replay failed:\n{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        eprint!("{}", String::from_utf8_lossy(&result.stdout));
    }

    fn cfg() -> Wlan {
        skyward_config::DeviceConfig::parse("[device]\ncodename='x'\n[wlan]\nmodules=[]\ninterface='wlan0'\nsupplicant='/vendor/bin/hw/wpa_supplicant'\nservice='a/b'\nprobe='http://example.test/'\nlibraries=['/system/lib64','/vendor/lib64']\nmodule_dirs=['/system_dlkm/lib/modules']\n").unwrap().wlan.unwrap()
    }

    struct ReplayClock {
        elapsed: Duration,
        interface_at: Duration,
        interface: PathBuf,
        rfkill_at: Option<(Duration, PathBuf)>,
        cancel_at: Option<(Duration, PowerRequests)>,
    }

    impl DriverClock for ReplayClock {
        fn elapsed(&self) -> Duration {
            self.elapsed
        }
        fn sleep(&mut self, duration: Duration) {
            self.elapsed += duration;
            if self
                .cancel_at
                .as_ref()
                .is_some_and(|(at, _)| self.elapsed >= *at)
            {
                self.cancel_at.take().unwrap().1.replace();
            }
            if let Some((at, node)) = &self.rfkill_at
                && self.elapsed >= *at
                && !node.exists()
            {
                fs::create_dir_all(node).unwrap();
                fs::write(node.join("type"), "wlan").unwrap();
                fs::write(node.join("soft"), "1").unwrap();
                fs::write(node.join("hard"), "0").unwrap();
            }
            let unblocked = self.rfkill_at.as_ref().is_none_or(|(_, node)| {
                fs::read_to_string(node.join("soft")).is_ok_and(|s| s.trim() == "0")
            });
            if self.elapsed >= self.interface_at && unblocked {
                fs::create_dir_all(&self.interface).unwrap();
            }
        }
    }

    #[test]
    fn restarted_session_ignores_old_async_results() {
        let (old, stop) = {
            let mut session = Pending::default();
            session.begin()
        };
        assert!(stop.load(Ordering::Acquire));
        // Same production admission holder as DHCP and reach, recreated when
        // the supplicant is restarted. An old result must not consume the new.
        let mut current = Pending::default();
        let (new, _) = current.begin();
        assert!(
            !current.finish(old),
            "a result from a previous session replaced the current result"
        );
        assert!(current.finish(new));
        assert!(
            !current.finish(new),
            "a duplicate result is consumed only once"
        );
    }

    #[test]
    fn leaving_invalidates_pending_results_and_stops_the_operation() {
        let mut pending = Pending::default();
        let (n, stop) = pending.begin();
        pending.cancel();
        assert!(stop.load(Ordering::Acquire));
        assert!(!pending.finish(n));
        assert!(!pending.is_pending());
    }

    #[test]
    fn off_cancels_the_driver_wait_without_waiting_for_its_deadline() {
        let mut cfg = cfg();
        cfg.interface_wait_ms = 60_000;
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        let requests = PowerRequests::default();
        let start = requests.replace();
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::from_secs(100),
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: Some((Duration::from_millis(300), requests)),
        };
        let result = wait_driver_at(&cfg, &net, dir.path(), &start, &mut clock, &mut || Ok(()));
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(clock.elapsed(), Duration::from_millis(300));
        assert!(!net.exists());
    }

    #[test]
    fn superseded_start_does_not_write_rfkill_even_if_interface_exists() {
        let mut cfg = cfg();
        cfg.unblock = true;
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("rfkill0");
        fs::create_dir(&node).unwrap();
        fs::write(node.join("type"), "wlan").unwrap();
        fs::write(node.join("soft"), "1").unwrap();
        let requests = PowerRequests::default();
        let first_on = requests.replace();
        let off = requests.replace();
        let second_on = requests.replace();
        assert!(!first_on.current());
        assert!(!off.current());
        assert!(second_on.current());
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::ZERO,
            interface: dir.path().into(),
            rfkill_at: None,
            cancel_at: None,
        };
        let result = wait_driver_at(&cfg, dir.path(), dir.path(), &first_on, &mut clock, &mut || Ok(()));
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(fs::read_to_string(node.join("soft")).unwrap(), "1");
        assert_eq!(clock.elapsed(), Duration::ZERO);
    }

    #[test]
    fn first_manual_start_waits_for_a_slow_driver() {
        // The trace proves >20 s is necessary; 25 s is a synthetic interface
        // arrival, not an inferred timestamp for the physical phone.
        let cfg = skyward_config::DeviceConfig::parse(
            "[device]\ncodename='x'\n[wlan]\nmodules=[]\ninterface='wlan0'\nsupplicant='/vendor/bin/hw/wpa_supplicant'\nservice='a/b'\nprobe='http://example.test/'\ninterface_wait_ms=60000\n"
        ).unwrap().wlan.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::from_secs(25),
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: None,
        };
        let ready = wait_driver_at(
            &cfg,
            &net,
            dir.path(),
            &PowerRequests::default().latest(),
            &mut clock,
            &mut || Ok(()),
        );
        assert!(
            ready.is_ok(),
            "one manual start must wait for delayed firmware/interface: {ready:?}"
        );
    }

    #[test]
    fn first_manual_start_releases_a_late_rfkill_before_interface() {
        let mut cfg = cfg();
        cfg.unblock = true;
        let dir = tempfile::tempdir().unwrap();
        let rfkill = dir.path().join("rfkill");
        fs::create_dir(&rfkill).unwrap();
        let net = dir.path().join("wlan0");
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::from_secs(3),
            interface: net.clone(),
            rfkill_at: Some((Duration::from_secs(2), rfkill.join("rfkill0"))),
            cancel_at: None,
        };
        let ready = wait_driver_at(
            &cfg,
            &net,
            &rfkill,
            &PowerRequests::default().latest(),
            &mut clock,
            &mut || Ok(()),
        );
        assert!(
            ready.is_ok(),
            "one manual start must release a newly published rfkill: {ready:?}"
        );
        assert_eq!(
            fs::read_to_string(rfkill.join("rfkill0/soft")).unwrap(),
            "0"
        );
    }

    #[test]
    fn published_interface_retries_enodev_until_ioctl_is_ready() {
        let mut cfg = cfg();
        cfg.interface_wait_ms = 60_000;
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        fs::create_dir(&net).unwrap();
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::ZERO,
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: None,
        };
        let mut calls = 0;
        let ready = wait_driver_at(
            &cfg,
            &net,
            dir.path(),
            &PowerRequests::default().latest(),
            &mut clock,
            &mut || {
                calls += 1;
                if calls <= 3 {
                    Err(io::Error::from_raw_os_error(libc::ENODEV))
                        .context("read the interface flags")
                } else {
                    Ok(())
                }
            },
        );
        assert!(ready.is_ok(), "published wlan0 must wait for ioctl: {ready:?}");
        assert_eq!(calls, 4);
        assert_eq!(clock.elapsed(), Duration::from_millis(300));
    }

    #[test]
    fn ioctl_errors_other_than_enodev_are_not_retried() {
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        fs::create_dir(&net).unwrap();
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::ZERO,
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: None,
        };
        for errno in [libc::EPERM, libc::EIO, libc::EINVAL] {
            let mut calls = 0;
            let error = wait_driver_at(
                &cfg, &net, dir.path(), &PowerRequests::default().latest(), &mut clock,
                &mut || {
                    calls += 1;
                    Err(io::Error::from_raw_os_error(errno)).context("read interface flags")
                },
            ).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().raw_os_error(), Some(errno));
            assert_eq!(calls, 1);
            assert_eq!(clock.elapsed(), Duration::ZERO);
        }
    }

    #[test]
    fn ioctl_readiness_shares_the_original_node_deadline() {
        let mut cfg = cfg();
        cfg.interface_wait_ms = 60_000;
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::from_millis(59_800),
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: None,
        };
        let mut calls = 0;
        let error = wait_driver_at(
            &cfg, &net, dir.path(), &PowerRequests::default().latest(), &mut clock,
            &mut || {
                calls += 1;
                Err(io::Error::from_raw_os_error(libc::ENODEV)).context("read interface flags")
            },
        ).unwrap_err();
        assert!(error.to_string().contains("in 60000 ms"));
        assert_eq!(clock.elapsed(), Duration::from_secs(60));
        assert_eq!(calls, 3, "publication must not reset the 60-second budget");
    }

    #[test]
    fn off_also_cancels_the_ioctl_readiness_retry() {
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        fs::create_dir(&net).unwrap();
        let power = PowerRequests::default();
        let request = power.replace();
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::ZERO,
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: Some((Duration::from_millis(300), power)),
        };
        let mut calls = 0;
        let error = wait_driver_at(
            &cfg, &net, dir.path(), &request, &mut clock,
            &mut || {
                calls += 1;
                Err(io::Error::from_raw_os_error(libc::ENODEV)).context("read interface flags")
            },
        ).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(clock.elapsed(), Duration::from_millis(300));
        assert_eq!(calls, 3);
    }

    #[test]
    fn missing_interface_stops_at_the_configured_total_deadline() {
        let mut cfg = cfg();
        cfg.interface_wait_ms = 60_000;
        let dir = tempfile::tempdir().unwrap();
        let net = dir.path().join("wlan0");
        let mut clock = ReplayClock {
            elapsed: Duration::ZERO,
            interface_at: Duration::from_secs(100),
            interface: net.clone(),
            rfkill_at: None,
            cancel_at: None,
        };
        let result = wait_driver_at(
            &cfg,
            &net,
            dir.path(),
            &PowerRequests::default().latest(),
            &mut clock,
            &mut || Ok(()),
        );
        assert!(result.unwrap_err().to_string().contains("in 60000 ms"));
        assert_eq!(clock.elapsed(), Duration::from_secs(60));
        assert!(!net.exists());
    }

    #[test]
    fn wlan_paths_keep_existing_roots_and_collapse_aliases() {
        let cfg = cfg();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let extra = dir.path().join("extra");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&extra).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        let missing = dir.path().join("missing");
        let roots = module_dirs(
            &cfg,
            &[
                source.clone(),
                missing.clone(),
                alias.clone(),
                extra.clone(),
            ],
        )
        .unwrap();
        assert_eq!(
            roots,
            [
                source.canonicalize().unwrap(),
                extra.canonicalize().unwrap()
            ]
        );
        assert_eq!(
            libraries(&cfg, Some(Path::new("/apex/vndk/lib64"))),
            "/system/lib64:/vendor/lib64:/apex/vndk/lib64"
        );
    }

    #[test]
    fn rfkill_only_unblocks_wlan_and_reports_missing_nodes() {
        let dir = tempfile::tempdir().unwrap();
        for (name, kind) in [("rfkill0", "bluetooth"), ("rfkill1", "wlan")] {
            let at = dir.path().join(name);
            fs::create_dir(&at).unwrap();
            fs::write(at.join("type"), kind).unwrap();
            fs::write(at.join("soft"), "1").unwrap();
            fs::write(at.join("hard"), "1").unwrap();
        }
        assert_eq!(unblock_at(dir.path()).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(dir.path().join("rfkill0/soft")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("rfkill1/soft")).unwrap(),
            "0"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("rfkill1/hard")).unwrap(),
            "1"
        );
        assert!(unblock_at(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn preparation_keeps_an_already_running_processor_running() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        fs::write(&state, "running\n").unwrap();
        let setting = Setting {
            path: state.to_string_lossy().into_owned(),
            value: "start".into(),
        };
        prepare(std::slice::from_ref(&setting)).unwrap();
        assert_eq!(fs::read_to_string(&state).unwrap(), "running\n");
        fs::write(&state, "offline\n").unwrap();
        prepare(&[setting]).unwrap();
        assert_eq!(fs::read_to_string(state).unwrap(), "start");
    }

    #[test]
    fn process_stdout_stderr_are_captured_and_child_can_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "head -c 20000 /dev/zero | tr '\\000' x; head -c 20000 /dev/zero | tr '\\000' y >&2",
        ]);
        let (mut child, logs) = ProcessLogs::spawn(&mut command, dir.path()).unwrap();
        assert!(child.wait().unwrap().success());
        // After the child exits, cancellation drains buffered tails from both pipes.
        drop(logs);
        let stdout = fs::read(dir.path().join("stdout.log")).unwrap();
        let stderr = fs::read(dir.path().join("stderr.log")).unwrap();
        assert_eq!(stdout.len(), 20_000);
        assert_eq!(stderr.len(), 20_000);
        assert!(stdout.iter().all(|&byte| byte == b'x'));
        assert!(stderr.iter().all(|&byte| byte == b'y'));
    }

    #[test]
    fn dropping_log_readers_drains_a_capped_chatty_child_within_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "while :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; printf 'yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy' >&2; done"]);
        let (mut child, logs) = ProcessLogs::spawn(&mut command, dir.path()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        for name in ["stdout.log", "stderr.log"] {
            while fs::metadata(dir.path().join(name)).unwrap().len() < LOG_LIMIT as u64 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "child did not fill {name}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
        let start = std::time::Instant::now();
        drop(logs);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "reader join exceeded its bounded drain window"
        );
        child.kill().unwrap();
        child.wait().unwrap();
        for name in ["stdout.log", "stderr.log"] {
            let output = fs::read(dir.path().join(name)).unwrap();
            assert_eq!(output.len(), LOG_LIMIT);
            assert!(output.ends_with(TRUNCATED));
        }
    }

    #[test]
    fn dropping_log_readers_is_bounded_when_a_descendant_keeps_pipes_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 2 & printf ready; printf ready >&2"]);
        let (mut child, logs) = ProcessLogs::spawn(&mut command, dir.path()).unwrap();
        assert!(child.wait().unwrap().success());
        let start = std::time::Instant::now();
        drop(logs);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "reader join exceeded its bounded drain window"
        );
        assert_eq!(fs::read(dir.path().join("stdout.log")).unwrap(), b"ready");
        assert_eq!(fs::read(dir.path().join("stderr.log")).unwrap(), b"ready");
    }

    #[test]
    fn each_log_is_bounded_while_excess_output_is_drained() {
        let mut input = io::Cursor::new(vec![b'x'; LOG_LIMIT * 3]);
        let mut output = Vec::new();
        drain(&mut input, &mut output, &AtomicBool::new(false)).unwrap();
        assert_eq!(input.position(), (LOG_LIMIT * 3) as u64);
        assert_eq!(output.len(), LOG_LIMIT);
        assert!(output.ends_with(TRUNCATED));
    }
}
