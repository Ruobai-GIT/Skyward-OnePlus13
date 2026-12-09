//! The phone's WLAN inside the recovery, on a thread of its own: the driver
//! brought up, the phone's own wpa_supplicant joining networks, and an
//! address asked for over DHCP and kept. The screen is told how things
//! stand each time that changes.

use anyhow::{Context, Result, bail, ensure};
use skyward_config::{Firmware, Wlan as Config};
use skyward_net::dhcp::{self, Kept, Lease};
use skyward_net::http::Servers;
use skyward_net::iface;
use skyward_net::reach::{self, Reach};
use skyward_net::supplicant::{self, Bss, Control, Event as Told, Security};
use skyward_net::wlan::{self, Joined, Link, Next, Power, Stage, Traffic, Wlan};
use skyward_sys::worker::{self, Teller};
use std::fs;
use std::net::Ipv4Addr;
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::thread;
use std::time::{Duration, Instant};

/// The first folder the firmware loader looks in that a recovery can
/// write.
const FIRMWARE: &str = "/etc/firmware";

/// Where a partition a firmware file is read from is mounted meanwhile.
const PARTITIONS: &str = "/skyward/wlan";

/// The supplicant's settings, and the folder of its control socket, in the
/// recovery service's own folder.
const HOME: &str = "/skyward/run/supplicant";

/// The user the supplicant takes on as it starts, who has to be able to
/// make its socket.
const WIFI: u32 = 1010;

/// How long the supplicant may take to open its control socket.
const SOCKET_WAIT: Duration = Duration::from_secs(10);

/// How long the supplicant gets to end once asked to.
const END_WAIT: Duration = Duration::from_secs(3);

/// How often a network joined is read for its signal.
const POLL: Duration = Duration::from_secs(5);

/// How often what went over the interface is counted, for how fast it
/// goes.
const TRAFFIC: Duration = Duration::from_secs(1);

/// How long after the network gave no address it is asked again.
const RETRY: Duration = Duration::from_secs(10);

/// What the screen asks of the WLAN.
pub enum Command {
    /// A separate, persistent opt-in. It never switches the radio on.
    Permission(bool),
    On,
    Off,
    Scan,
    Join {
        ssid: Vec<u8>,
        name: String,
        security: Security,
        password: String,
    },
    Leave,
}

/// What comes to the thread: a command, how asking for an address went,
/// how far the network joined reaches, or that the screen has let the
/// thread go.
enum Inbox {
    Command(crate::wlan_support::StartRequest, Command),
    Address(u64, Result<Asked>),
    Reach(u64, Reach),
    End,
}

enum Asked {
    Got(Lease),
    Kept(Kept),
}

/// What the thread tells the screen: how the WLAN stands, or how fast data
/// went over it in the last second.
enum Report {
    Wlan(crate::wlan_support::StartRequest, Wlan),
    Traffic(crate::wlan_support::StartRequest, Traffic),
}

pub struct Worker {
    /// What the thread is asked, each of which wakes it.
    inbox: Teller<Inbox>,
    power: crate::wlan_support::PowerRequests,
    /// Shared so a queued On sees revocation before the thread drains it.
    allowed: Arc<AtomicBool>,
    /// What the screen is told. The thread is waited for once it has been
    /// asked to end.
    worker: worker::Worker<Report>,
}

impl Worker {
    /// Start the thread, with the WLAN off. `modules` are the folders the
    /// driver's modules are found in, `libraries` the bundle of the vendor
    /// interface's libraries, and `servers` where the DNS servers the
    /// network gives are kept for whoever looks names up.
    pub fn start(
        cfg: Config,
        modules: Vec<PathBuf>,
        libraries: Option<PathBuf>,
        servers: Servers,
        allowed: bool,
    ) -> Result<Worker> {
        let (inbox, asked) = worker::telling().context("make the WLAN thread's inbox")?;
        let back = inbox.clone();
        let power = crate::wlan_support::PowerRequests::default();
        let request = power.latest();
        let allowed = Arc::new(AtomicBool::new(allowed));
        let station_allowed = Arc::clone(&allowed);
        let worker = worker::Worker::start("wlan", move |tell| {
            let mut s = Station {
                cfg,
                modules,
                libraries,
                servers,
                allowed: station_allowed,
                state: Wlan::default(),
                request,
                reported: None,
                running: None,
                back,
                tell,
            };
            s.run(&asked);
        })?;
        Ok(Worker {
            inbox,
            worker,
            power,
            allowed,
        })
    }

    pub fn send(&self, c: Command) {
        if let Command::Permission(allowed) = &c {
            self.allowed.store(*allowed, Ordering::SeqCst);
        }
        let request = if matches!(&c, Command::On | Command::Off | Command::Permission(_)) {
            self.power.replace()
        } else {
            self.power.latest()
        };
        self.inbox.tell(Inbox::Command(request, c));
    }

    /// Readable while the screen has something to be told.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// How the WLAN stands now, and how fast data went over it in the last
    /// second, each if told since the last call.
    pub fn told(&self) -> (Option<Wlan>, Option<Traffic>) {
        let (mut wlan, mut traffic) = (None, None);
        for report in self.worker.events() {
            match report {
                Report::Wlan(request, w) if request.current() => wlan = Some((request, w)),
                Report::Traffic(request, t) if request.current() => traffic = Some((request, t)),
                _ => {}
            }
        }
        // A newer request may arrive while an accumulated batch is drained.
        // Recheck the values kept from that batch before returning to the UI.
        (
            wlan.and_then(|(request, w)| request.current().then_some(w)),
            traffic.and_then(|(request, t)| request.current().then_some(t)),
        )
    }
}

impl Drop for Worker {
    /// The WLAN goes off with the thread.
    fn drop(&mut self) {
        self.power.replace();
        self.inbox.tell(Inbox::End);
    }
}

/// The supplicant running, and the address the network gave.
struct Running {
    request: crate::wlan_support::StartRequest,
    child: Child,
    _logs: crate::wlan_support::ProcessLogs,
    control: Control,
    monitor: Control,
    mac: [u8; 6],
    found: Vec<Bss>,
    lease: Option<Held>,
    /// The thread asking for an address or to keep one, and its number;
    /// what an earlier one answers is let go.
    asking: crate::wlan_support::Pending,
    /// Admission for the last look at reachability, invalidated when leaving.
    probing: crate::wlan_support::Pending,
    /// When to ask for an address again after the network gave none.
    retry_at: Option<Instant>,
    polled_at: Instant,
    /// What had gone over the interface when last counted, while it has an
    /// address.
    counted: Option<Counted>,
}

/// The interface's totals in and out, in bytes, and when they were read.
#[derive(Clone, Copy)]
struct Counted {
    at: Instant,
    rx: u64,
    tx: u64,
}

/// A lease, when it was given, and how far keeping it has come: 0 asks its
/// server at the renewal time, 1 any server at the rebinding time, 2 lets
/// it go when it runs out.
struct Held {
    lease: Lease,
    at: Instant,
    phase: u8,
}

impl Held {
    fn due(&self) -> Instant {
        let after = match self.phase {
            0 => self.lease.renew,
            1 => self.lease.rebind,
            _ => self.lease.seconds,
        };
        self.at + Duration::from_secs(after.into())
    }
}

struct Station {
    cfg: Config,
    modules: Vec<PathBuf>,
    libraries: Option<PathBuf>,
    servers: Servers,
    allowed: Arc<AtomicBool>,
    state: Wlan,
    /// The request actually being handled, not a newer command still queued.
    request: crate::wlan_support::StartRequest,
    reported: Option<(crate::wlan_support::StartRequest, Wlan)>,
    running: Option<Running>,
    /// What a thread asking for an address, or looking how far the
    /// network reaches, answers to: the thread's own inbox.
    back: Teller<Inbox>,
    tell: Teller<Report>,
}

impl Station {
    fn run(&mut self, asked: &worker::Told<Inbox>) {
        loop {
            let mut fds = vec![libc::pollfd {
                fd: asked.fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            if let Some(r) = &self.running {
                fds.push(libc::pollfd {
                    fd: r.monitor.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let timeout = self.next().map_or(-1, |at| {
                at.saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(60_000) as i32
            });
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                let e = std::io::Error::last_os_error();
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted,
                    "poll the WLAN thread's inputs: {e}"
                );
            }
            for message in asked.take() {
                match message {
                    Inbox::Command(request, c) if request.current() => self.command(request, c),
                    Inbox::Command(_, _) => {}
                    Inbox::Address(n, answer) => self.addressed(n, answer),
                    Inbox::Reach(n, reach) => self.reached(n, reach),
                    Inbox::End => return self.off(),
                }
            }
            self.listen();
            self.timers();
            self.report();
        }
    }

    /// Every state report, including immediate Starting, shares one cache.
    /// A new request must be acknowledged even if its value is also Off.
    fn report(&mut self) {
        if !self.request.current()
            || self
                .reported
                .as_ref()
                .is_some_and(|(request, state)| request.current() && state == &self.state)
        {
            return;
        }
        self.reported = Some((self.request.clone(), self.state.clone()));
        self.tell
            .tell(Report::Wlan(self.request.clone(), self.state.clone()));
    }

    /// The soonest a timer is due.
    fn next(&self) -> Option<Instant> {
        let r = self.running.as_ref()?;
        let poll = matches!(
            self.state.joined,
            Some(Joined {
                stage: Stage::Connected(_),
                ..
            })
        )
        .then(|| r.polled_at + POLL);
        let count = r
            .lease
            .as_ref()
            .map(|_| r.counted.map_or_else(Instant::now, |c| c.at + TRAFFIC));
        [
            r.lease
                .as_ref()
                .filter(|_| !r.asking.is_pending())
                .map(Held::due),
            r.retry_at,
            poll,
            count,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn command(&mut self, request: crate::wlan_support::StartRequest, c: Command) {
        if !request.current() {
            return;
        }
        self.request = request.clone();
        match c {
            // Permission is already published by Worker::send; in particular a
            // skipped, old permission command cannot resurrect an old On.
            Command::Permission(_) => self.off(),
            Command::On => self.on(request),
            Command::Off => self.off(),
            Command::Scan => {
                if let Some(r) = &self.running {
                    // A scan under way answers FAIL-BUSY, and its results
                    // come all the same.
                    if let Err(e) = r.control.ask("SCAN") {
                        self.lost(e);
                    }
                }
            }
            Command::Join {
                ssid,
                name,
                security,
                password,
            } => {
                self.unaddress();
                let mut joined = Joined {
                    ssid,
                    name,
                    security,
                    stage: Stage::Joining,
                };
                if let Err(e) = self.join(&joined, &password) {
                    let _ = skyward_sys::kmsg(&format!("joining {} failed: {e:#}", joined.name));
                    joined.stage = Stage::Failed;
                }
                self.state.joined = Some(joined);
            }
            Command::Leave => {
                self.unaddress();
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
                self.state.joined = None;
            }
        }
    }

    fn on(&mut self, request: crate::wlan_support::StartRequest) {
        if !request.current() {
            return;
        }
        if !self.allowed.load(Ordering::SeqCst) {
            if self.running.is_some() {
                self.off();
            } else {
                self.state = Wlan::default();
            }
            return;
        }
        if self.running.as_ref().is_some_and(|r| r.request.current()) {
            return;
        }
        if self.running.is_some() {
            self.off();
        }
        self.state.power = Power::Starting;
        self.report();
        // One manual On owns at most three complete startup attempts, including
        // the first. The inner driver wait owns its separate, unchanged budget.
        for attempt in 1..=3 {
            if !request.current() {
                return self.off();
            }
            match self.start(&request) {
                Ok(r) => {
                    self.running = Some(r);
                    if !request.current() {
                        return self.off();
                    }
                    self.state.power = Power::On;
                    self.command(request.clone(), Command::Scan);
                    return;
                }
                Err(e) => {
                    // start() tears down any child it created before failing.
                    // Clear address/interface state before another attempt;
                    // never unload the driver or restart ADSP/secure services.
                    self.off();
                    if !request.current() {
                        return;
                    }
                    let _ = skyward_sys::kmsg(&format!(
                        "WLAN startup attempt {attempt}/3 failed: {e:#}"
                    ));
                    if attempt == 3 {
                        self.state.power = Power::Failed(format!("{e:#}"));
                        return;
                    }
                    self.state.power = Power::Starting;
                }
            }
        }
    }

    fn start(&self, request: &crate::wlan_support::StartRequest) -> Result<Running> {
        self.cfg.require_enabled()?;
        bring_up(&self.cfg, &self.modules, request)?;
        let (mut child, logs) = start_supplicant(&self.cfg, self.libraries.as_deref(), request)?;
        let socket = Path::new(HOME).join("sockets").join(&self.cfg.interface);
        let connected = (|| -> Result<(Control, Control)> {
            request.check()?;
            let control = Control::open(&socket)?;
            ensure!(
                control.ask("PING")?.trim_end() == "PONG",
                "wpa_supplicant does not answer PING"
            );
            let monitor = Control::open(&socket)?;
            monitor.attach()?;
            request.check()?;
            Ok((control, monitor))
        })();
        let (control, monitor) = match connected {
            Ok(both) => both,
            Err(e) => {
                end(&mut child, None);
                return Err(e);
            }
        };
        let mac = match iface::hardware_address(&self.cfg.interface) {
            Ok(mac) => mac,
            Err(error) => {
                end(&mut child, Some(&control));
                return Err(error);
            }
        };
        Ok(Running {
            request: request.clone(),
            child,
            _logs: logs,
            control,
            monitor,
            mac,
            found: Vec::new(),
            lease: None,
            asking: crate::wlan_support::Pending::default(),
            probing: crate::wlan_support::Pending::default(),
            retry_at: None,
            polled_at: Instant::now(),
            counted: None,
        })
    }

    fn off(&mut self) {
        self.unaddress();
        if let Some(mut r) = self.running.take() {
            end(&mut r.child, Some(&r.control));
        }
        if self.cfg.permitted()
            && let Err(e) = iface::set_up(&self.cfg.interface, false)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        self.state = Wlan::default();
    }

    /// The supplicant no longer answers: the WLAN is off, and why is said.
    fn lost(&mut self, e: anyhow::Error) {
        let _ = skyward_sys::kmsg(&format!("the WLAN went away: {e:#}"));
        self.off();
        self.state.power = Power::Failed(format!("{e:#}"));
    }

    fn join(&self, joined: &Joined, password: &str) -> Result<()> {
        let r = self.running.as_ref().context("the WLAN is off")?;
        r.control.order("REMOVE_NETWORK all")?;
        let id: u32 = r
            .control
            .ask("ADD_NETWORK")?
            .trim()
            .parse()
            .context("wpa_supplicant numbered the network with no number")?;
        // One the last scan did not see may hide its name, as one added by
        // hand may.
        let hidden = !r.found.iter().any(|b| b.ssid == joined.ssid);
        for c in supplicant::network_commands(id, &joined.ssid, joined.security, password, hidden)?
        {
            r.control.order(&c)?;
        }
        r.control.order(&format!("SELECT_NETWORK {id}"))
    }

    /// Read what the supplicant has told.
    fn listen(&mut self) {
        let Some(r) = &self.running else { return };
        let messages = match r.monitor.messages() {
            Ok(m) => m,
            Err(e) => return self.lost(e),
        };
        for m in messages {
            let Some(told) = supplicant::event(&m) else {
                continue;
            };
            match told {
                Told::ScanResults => {
                    if let Err(e) = self.read_scan() {
                        return self.lost(e);
                    }
                }
                Told::ScanFailed => {}
                Told::Terminating => return self.lost(anyhow::anyhow!("wpa_supplicant ended")),
                other => self.joining(&other),
            }
        }
    }

    fn read_scan(&mut self) -> Result<()> {
        let r = self
            .running
            .as_mut()
            .expect("scan results come from a supplicant running");
        let mut found = Vec::new();
        let mut first = 0;
        loop {
            let page = supplicant::bss_list(&r.control.ask(&supplicant::bss_command(first))?)?;
            let Some(last) = page.last() else { break };
            first = last.id + 1;
            found.extend(page);
        }
        self.state.networks = wlan::networks(&found);
        r.found = found;
        Ok(())
    }

    fn joining(&mut self, told: &Told) {
        let Some(j) = &mut self.state.joined else {
            return;
        };
        match j.on(told) {
            Next::Show => {}
            Next::Address => self.ask_address(),
            Next::Unaddress => self.unaddress(),
            Next::Forget => {
                self.unaddress();
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
            }
        }
    }

    /// Ask the network for an address, on a thread of its own.
    fn ask_address(&mut self) {
        let interface = self.cfg.interface.clone();
        let back = self.back.clone();
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        let (n, stop) = r.asking.begin();
        let mac = r.mac;
        let keeping = r.lease.as_ref().map(|h| (h.lease.clone(), h.phase));
        let request = r.request.clone();
        thread::spawn(move || {
            let began = Instant::now();
            let mut events = 0_usize;
            let mut suppressed = 0_usize;
            let mut observe = |event| {
                if stop.load(Ordering::Acquire) || !request.current() {
                    return;
                }
                // The DHCP observer carries protocol categories only. Never log
                // packet bytes, client identifiers, network names, or passwords.
                if events < 48 {
                    let _ = skyward_sys::kmsg(&format!(
                        "WLAN DHCP: request={n} elapsed_ms={} event={event:?}",
                        began.elapsed().as_millis()
                    ));
                    events += 1;
                } else {
                    suppressed = suppressed.saturating_add(1);
                }
            };
            let answer = match keeping {
                None => dhcp::obtain_observed(&interface, mac, &stop, &mut observe).map(Asked::Got),
                Some((lease, phase)) => {
                    dhcp::keep_observed(&interface, mac, &lease, phase > 0, &stop, &mut observe)
                        .map(Asked::Kept)
                }
            };
            let active = !stop.load(Ordering::Acquire) && request.current();
            let result = if !active {
                "cancelled"
            } else {
                match &answer {
                    Ok(Asked::Got(_)) => "lease_received",
                    Ok(Asked::Kept(Kept::Kept(_))) => "lease_kept",
                    Ok(Asked::Kept(Kept::Refused)) => "nak",
                    Ok(Asked::Kept(Kept::Unanswered)) => "unanswered",
                    Err(error) if error.is::<skyward_net::Stopped>() => "cancelled",
                    Err(_) => "failed",
                }
            };
            let _ = skyward_sys::kmsg(&format!(
                "WLAN DHCP: request={n} elapsed_ms={} result={result} events_suppressed={suppressed}",
                began.elapsed().as_millis()
            ));
            back.tell(Inbox::Address(n, answer));
        });
    }

    fn addressed(&mut self, n: u64, answer: Result<Asked>) {
        let Some(r) = &mut self.running else { return };
        if !r.request.current() || !r.asking.finish(n) {
            return;
        }
        let lease = match answer {
            Ok(Asked::Got(lease)) | Ok(Asked::Kept(Kept::Kept(lease))) => lease,
            Ok(Asked::Kept(Kept::Unanswered)) => {
                if let Some(h) = &mut r.lease {
                    h.phase += 1;
                }
                return;
            }
            Ok(Asked::Kept(Kept::Refused)) => {
                self.unaddress();
                return self.ask_address();
            }
            Err(e) if e.is::<skyward_net::Stopped>() => return,
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("no address: {e:#}"));
                r.retry_at = Some(Instant::now() + RETRY);
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::NoAddress(format!("{e:#}"));
                }
                return;
            }
        };
        let same = r.lease.as_ref().is_some_and(|h| {
            (h.lease.address, h.lease.mask, h.lease.router)
                == (lease.address, lease.mask, lease.router)
        });
        let same_dns = r.lease.as_ref().is_some_and(|h| h.lease.dns == lease.dns);
        if !same
            && let Err(e) =
                iface::configure(&self.cfg.interface, lease.address, lease.mask, lease.router)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
            r.retry_at = Some(Instant::now() + RETRY);
            if let Some(j) = &mut self.state.joined {
                j.stage = Stage::NoAddress(format!("{e:#}"));
            }
            return;
        }
        let _ = skyward_sys::kmsg(&format!(
            "{} has {} ({}) through {:?} for {} s, kept again after {} s",
            self.cfg.interface, lease.address, lease.mask, lease.router, lease.seconds, lease.renew
        ));
        *self
            .servers
            .lock()
            .expect("the DNS servers are not held by a thread that panicked") = lease.dns.clone();
        let mut link = Link::new(&lease, r.mac);
        // An address kept keeps how far its network was found to reach; a
        // new one has it looked at.
        link.reach = match &self.state.joined {
            Some(Joined {
                stage: Stage::Connected(had),
                ..
            }) if same && same_dns => had.reach.clone(),
            _ => None,
        };
        let look = link.reach.is_none().then(|| lease.dns.clone());
        r.lease = Some(Held {
            lease,
            at: Instant::now(),
            phase: 0,
        });
        if let Some(j) = &mut self.state.joined {
            j.stage = Stage::Connected(link);
        }
        if let Some(dns) = look {
            self.probe(dns);
        }
        self.poll_link();
    }

    /// Look how far the network joined reaches, on a thread of its own, the
    /// page's name looked up in the network's own DNS servers, `dns`.
    fn probe(&mut self, dns: Vec<Ipv4Addr>) {
        let (page, back) = (self.cfg.probe.clone(), self.back.clone());
        let Some(r) = &mut self.running else { return };
        let (n, stop) = r.probing.begin();
        let request = r.request.clone();
        thread::spawn(move || {
            let began = Instant::now();
            let mut events = 0_usize;
            let mut suppressed = 0_usize;
            let reach = reach::probe_observed(&page, &dns, |event| {
                if stop.load(Ordering::Acquire) || !request.current() {
                    return;
                }
                if events < 16 {
                    let _ = skyward_sys::kmsg(&format!(
                        "WLAN reach: request={n} elapsed_ms={} phase={event:?}",
                        began.elapsed().as_millis()
                    ));
                    events += 1;
                } else {
                    suppressed = suppressed.saturating_add(1);
                }
            });
            let active = !stop.load(Ordering::Acquire) && request.current();
            let result = if active {
                reach_class(&reach)
            } else {
                "cancelled"
            };
            let _ = skyward_sys::kmsg(&format!(
                "WLAN reach: request={n} elapsed_ms={} result={result} events_suppressed={suppressed}",
                began.elapsed().as_millis()
            ));
            if active {
                back.tell(Inbox::Reach(n, reach));
            }
        });
    }

    fn reached(&mut self, n: u64, reach: Reach) {
        if self
            .running
            .as_mut()
            .is_none_or(|r| !r.request.current() || !r.probing.finish(n))
        {
            return;
        }
        let Some(Joined {
            stage: Stage::Connected(link),
            ..
        }) = &mut self.state.joined
        else {
            return;
        };
        let _ = skyward_sys::kmsg(&format!(
            "WLAN reach applied: request={n} interface={} result={}",
            self.cfg.interface,
            reach_class(&reach)
        ));
        link.reach = Some(reach);
    }

    /// Give the address back, and stop asking for one or keeping it.
    fn unaddress(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        r.asking.cancel();
        r.probing.cancel();
        if r.lease.take().is_some()
            && let Err(e) = iface::unconfigure(&self.cfg.interface)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        // Nothing goes over a network left, and counting starts afresh on
        // the next one.
        if r.counted.take().is_some() {
            self.tell
                .tell(Report::Traffic(self.request.clone(), Traffic::default()));
        }
        self.servers
            .lock()
            .expect("the DNS servers are not held by a thread that panicked")
            .clear();
    }

    fn timers(&mut self) {
        let now = Instant::now();
        let Some(r) = &mut self.running else { return };
        if r.retry_at.is_some_and(|at| now >= at) {
            r.retry_at = None;
            return self.ask_address();
        }
        if !r.asking.is_pending()
            && let Some(h) = &r.lease
            && now >= h.due()
        {
            if h.phase >= 2 {
                // The lease ran out with no server to keep it.
                self.unaddress();
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::Addressing;
                }
            }
            return self.ask_address();
        }
        if now >= r.polled_at + POLL {
            self.poll_link();
        }
        if let Some(r) = &self.running
            && r.lease.is_some()
            && r.counted.is_none_or(|c| now >= c.at + TRAFFIC)
        {
            self.count(now);
        }
    }

    /// Read what has gone over the interface, and tell how fast it went
    /// since the last reading.
    fn count(&mut self, now: Instant) {
        let stats = Path::new("/sys/class/net")
            .join(&self.cfg.interface)
            .join("statistics");
        let read = |name: &str| -> Result<u64> {
            let path = stats.join(name);
            let text =
                fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            text.trim()
                .parse()
                .with_context(|| format!("{} holds no count", path.display()))
        };
        let (rx, tx) = match (read("rx_bytes"), read("tx_bytes")) {
            (Ok(rx), Ok(tx)) => (rx, tx),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let Some(r) = &mut self.running else { return };
        if let Some(c) = r.counted {
            let secs = now.duration_since(c.at).as_secs_f64();
            let rate = |total: u64, before: u64| {
                (total.saturating_sub(before) as f64 / secs).round() as u64
            };
            self.tell.tell(Report::Traffic(
                self.request.clone(),
                Traffic {
                    rx: rate(rx, c.rx),
                    tx: rate(tx, c.tx),
                },
            ));
        }
        r.counted = Some(Counted { at: now, rx, tx });
    }

    /// Read the network joined for its signal and speed.
    fn poll_link(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.polled_at = Instant::now();
        let Some(Joined {
            stage: Stage::Connected(link),
            ..
        }) = &mut self.state.joined
        else {
            return;
        };
        // A plain STATUS has Android's supplicant tell every listener again
        // that the network is connected; this one leaves that out.
        let (signal, status) = match (
            r.control.ask("SIGNAL_POLL"),
            r.control.ask("STATUS-NO_EVENTS"),
        ) {
            (Ok(signal), Ok(status)) => (signal, status),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let fields = supplicant::fields(&signal);
        if let Some(rssi) = fields.get("RSSI").and_then(|v| v.parse().ok()) {
            link.signal = rssi;
        }
        if let Some(f) = fields.get("FREQUENCY").and_then(|v| v.parse().ok()) {
            link.frequency = f;
        }
        link.speed = fields.get("LINKSPEED").and_then(|v| v.parse().ok());
        link.generation = supplicant::fields(&status)
            .get("wifi_generation")
            .and_then(|v| v.parse().ok());
    }
}

/// Diagnostics keep the final category, never a redirect URL or resolver text.
fn reach_class(reach: &Reach) -> &'static str {
    match reach {
        Reach::Online => "online",
        Reach::Login(_) => "login",
        Reach::Offline(_) => "offline",
    }
}

/// Load the driver where its interface is not there yet, and bring the
/// interface up.
fn bring_up(
    cfg: &Config,
    modules: &[PathBuf],
    request: &crate::wlan_support::StartRequest,
) -> Result<()> {
    cfg.require_enabled()?;
    request.check()?;
    if cfg.experimental {
        skyward_sys::kmsg("WIFI_EXPERIMENTAL: manual opt-in; driver stability is unverified")?;
    }
    let net = Path::new("/sys/class/net").join(&cfg.interface);
    if !net.exists() {
        for file in &cfg.firmware {
            request.check()?;
            place(file)?;
        }
        request.check()?;
        crate::wlan_support::prepare(&cfg.prepare)?;
        if cfg.prepare_wait_ms != 0 {
            let until = Instant::now() + Duration::from_millis(cfg.prepare_wait_ms);
            while Instant::now() < until {
                request.check()?;
                thread::sleep(
                    Duration::from_millis(100).min(until.saturating_duration_since(Instant::now())),
                );
            }
        }
        request.check()?;
        if cfg.experimental || !cfg.module_dirs.is_empty() {
            let directories = crate::wlan_support::module_dirs(cfg, modules)?;
            for path in skyward_modules::wlan::load(&directories, &cfg.modules)? {
                skyward_sys::kmsg(&format!("loaded WLAN module {}", path.display()))?;
            }
        } else {
            // Existing device configurations retain the original module loader;
            // the cross-root planner is opt-in for the new experimental path.
            for path in skyward_modules::load(modules, &cfg.modules)? {
                skyward_sys::kmsg(&format!("loaded WLAN module {}", path.display()))?;
            }
        }
        for w in &cfg.writes {
            request.check()?;
            fs::write(&w.path, &w.value)
                .with_context(|| format!("write {} to {}", w.value, w.path))?;
        }
    }
    crate::wlan_support::wait_driver_at(
        cfg,
        &net,
        Path::new("/sys/class/rfkill"),
        request,
        &mut crate::wlan_support::WallClock::start(),
        &mut || iface::set_up(&cfg.interface, true),
    )
}

/// Put a file the driver asks for where the firmware loader looks. One the
/// phone may be without is passed over where the phone has none, and the
/// loader then tells the driver so, as it does in the phone's own system.
fn place(file: &Firmware) -> Result<()> {
    let to = Path::new(FIRMWARE).join(&file.name);
    let dir = to.parent().expect("a firmware file is in a folder");
    fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))?;
    let held = |path: &Path| match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if file.optional && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let bytes = match &file.partition {
        None => held(Path::new(&file.path)).with_context(|| format!("read {}", file.path))?,
        Some(partition) => {
            let at = Path::new(PARTITIONS).join(partition);
            fs::create_dir_all(&at).with_context(|| format!("make {}", at.display()))?;
            skyward_block::mount::mount_ro(&Path::new(skyward_block::BY_NAME).join(partition), &at)?;
            let read = held(&at.join(&file.path)).with_context(|| format!("read {} on {partition}", file.path));
            skyward_block::mount::umount(&at)?;
            read?
        }
    };
    match bytes {
        Some(bytes) => fs::write(&to, bytes).with_context(|| format!("write {}", to.display())),
        None => skyward_sys::kmsg(&format!("the phone has no {}, and the driver starts without it", file.path)),
    }
}

/// Start the supplicant on the interface, and wait for its control socket.
fn start_supplicant(
    cfg: &Config,
    libraries: Option<&Path>,
    request: &crate::wlan_support::StartRequest,
) -> Result<(Child, crate::wlan_support::ProcessLogs)> {
    request.check()?;
    let home = Path::new(HOME);
    let sockets = home.join("sockets");
    fs::create_dir_all(&sockets).with_context(|| format!("make {}", sockets.display()))?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("open {} to the supplicant", home.display()))?;
    std::os::unix::fs::chown(&sockets, Some(WIFI), Some(WIFI))
        .with_context(|| format!("give {} to the supplicant", sockets.display()))?;
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o770))
        .with_context(|| format!("keep {} to the supplicant", sockets.display()))?;
    let settings = home.join("wpa_supplicant.conf");
    fs::write(
        &settings,
        format!(
            "ctrl_interface={}\nupdate_config=0\np2p_disabled=1\npmf=1\nsae_pwe=2\n",
            sockets.display()
        ),
    )
    .with_context(|| format!("write {}", settings.display()))?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("open {} to the supplicant", settings.display()))?;
    let socket = sockets.join(&cfg.interface);
    // One an earlier run left would answer nothing.
    if socket.exists() {
        fs::remove_file(&socket).with_context(|| format!("take away {}", socket.display()))?;
    }
    let mut command = Process::new(&cfg.supplicant);
    command
        .args(["-i", &cfg.interface, "-D", "nl80211", "-c"])
        .arg(&settings)
        .env(
            "LD_LIBRARY_PATH",
            crate::wlan_support::libraries(cfg, libraries),
        )
        .current_dir("/")
        .stdin(Stdio::null());
    let (mut child, logs) = crate::wlan_support::ProcessLogs::spawn(&mut command, home)
        .with_context(|| {
            format!(
                "start {}; diagnostics: {HOME}/stdout.log and stderr.log",
                cfg.supplicant
            )
        })?;
    let until = Instant::now() + SOCKET_WAIT;
    let ready = (|| -> Result<()> {
        request.check()?;
        while !socket.exists() || !crate::services::registered(&cfg.service) {
            request.check()?;
            if let Some(status) = child.try_wait().context("look at wpa_supplicant")? {
                bail!(
                    "wpa_supplicant ended as it started: {status}; see {HOME}/stdout.log and stderr.log"
                );
            }
            if Instant::now() >= until {
                bail!(
                    "wpa_supplicant opened no control socket or registered no {} in {} seconds; see {HOME}/stdout.log and stderr.log",
                    cfg.service,
                    SOCKET_WAIT.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(100));
        }
        request.check()?;
        Ok(())
    })();
    if let Err(error) = ready {
        end(&mut child, None);
        return Err(error);
    }
    Ok((child, logs))
}

/// End the supplicant: asked to, where it can be, and killed after a while.
fn end(child: &mut Child, control: Option<&Control>) {
    if let Some(c) = control {
        let _ = c.ask("TERMINATE");
        let until = Instant::now() + END_WAIT;
        while Instant::now() < until {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
