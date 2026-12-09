//! Whether a network joined reaches the internet, told as the phone's own
//! system tells it: a page the phone maker keeps answers 204 and nothing
//! more, and a network that wants a login in a browser first answers in
//! its stead, most often sending on to its login page.

use crate::{deadline, dns};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use ureq::http::Uri;

/// How long reaching the page may take, and how long its answer may.
const WAIT: Duration = Duration::from_secs(5);

/// The complete probe, including DNS and every address attempted.
const TOTAL_WAIT: Duration = Duration::from_secs(20);

/// The most of an answer read for its status and headers.
const HEAD: usize = 16 * 1024;

/// How far a network joined reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// The page answered as it does.
    Online,
    /// The network answered in the page's stead: it wants a login in a
    /// browser first, at the page it sends on to where it names one.
    Login(Option<String>),
    /// Nothing answered, or not as either would: why.
    Offline(String),
}

impl std::fmt::Display for Reach {
    /// How far a network reaches, said of the network.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reach::Online => f.write_str("reaches the internet"),
            Reach::Login(Some(page)) => write!(f, "wants a login in a browser first, at {page}"),
            Reach::Login(None) => f.write_str("wants a login in a browser first"),
            Reach::Offline(why) => write!(f, "does not reach the internet: {why}"),
        }
    }
}

/// A connectivity probe's progress, without network names, addresses,
/// URLs, header values or response bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeEvent {
    DnsStarted { servers: usize },
    DnsResolved { addresses: usize },
    TcpConnecting { attempt: usize },
    TcpConnected,
    HttpStarted,
    /// `redirected` records only whether a Location header exists.
    HttpStatus { code: u16, redirected: bool },
}

/// Probe with synchronous progress observations. Observers should return
/// promptly; their time consumes the same operation budget.
pub fn probe_observed(page: &str, servers: &[Ipv4Addr], mut observe: impl FnMut(ProbeEvent)) -> Reach {
    match answer(page, servers, &mut observe) {
        Ok((code, location)) => judge(page, code, location),
        Err(e) => Reach::Offline(format!("{e:#}")),
    }
}

/// Ask `page`, a plain HTTP address, looking its host up in `servers`.
pub fn probe(page: &str, servers: &[Ipv4Addr]) -> Reach {
    probe_observed(page, servers, |_| {})
}

/// How far a network reaches, by what `page` answered: 204 is the page
/// itself, another answer a browser would show or follow is the network's
/// login, and any other is neither.
fn judge(page: &str, code: u16, location: Option<String>) -> Reach {
    match code {
        204 => Reach::Online,
        200..=399 => Reach::Login(location),
        _ => Reach::Offline(format!("{page} answered {code}")),
    }
}

/// What `page` answers: its status, and where it sends on to.
fn answer(page: &str, servers: &[Ipv4Addr], observe: &mut impl FnMut(ProbeEvent)) -> Result<(u16, Option<String>)> {
    let until = Instant::now() + TOTAL_WAIT;
    let uri: Uri = page.parse().with_context(|| format!("{page} is not an address"))?;
    let host = uri.host().with_context(|| format!("{page} names no host"))?;
    observe(ProbeEvent::DnsStarted { servers: servers.len() });
    let addresses = dns::lookup_before(host, servers, until).context("DNS lookup for the connectivity probe")?;
    observe(ProbeEvent::DnsResolved { addresses: addresses.len() });
    answer_at(&uri, &addresses, until, observe)
}

fn answer_at(uri: &Uri, addresses: &[Ipv4Addr], until: Instant, observe: &mut impl FnMut(ProbeEvent)) -> Result<(u16, Option<String>)> {
    let (host, authority) = match (uri.host(), uri.authority()) {
        (Some(host), Some(authority)) => (host, authority.as_str()),
        _ => bail!("{uri} names no host"),
    };
    let port = uri.port_u16().unwrap_or(80);
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    let mut tried = Vec::new();
    for (index, address) in addresses.iter().enumerate() {
        observe(ProbeEvent::TcpConnecting { attempt: index + 1 });
        let at = SocketAddr::new(IpAddr::V4(*address), port);
        let wait = deadline::remaining(until).context("TCP connect deadline for the connectivity probe")?.min(WAIT);
        match TcpStream::connect_timeout(&at, wait) {
            Ok(stream) => {
                observe(ProbeEvent::TcpConnected);
                observe(ProbeEvent::HttpStarted);
                let answer = ask(stream, authority, path, until).with_context(|| format!("ask {uri} at {at}"));
                if let Ok((code, location)) = &answer {
                    observe(ProbeEvent::HttpStatus { code: *code, redirected: location.is_some() });
                }
                return answer;
            }
            Err(e) => tried.push(format!("{at}: {e}")),
        }
    }
    Err(anyhow!("could not reach {host}: {}", tried.join("; ")))
}

/// Ask over `stream` for `path` of `authority`, and read the head of the
/// answer. Some networks' gateways answer only a request whose header
/// names are spelled as browsers spell them, Host with a capital, and the
/// HTTP client the rest of the recovery uses writes every name in small
/// letters, so the request is written here as a browser writes it.
fn ask(mut stream: TcpStream, authority: &str, path: &str, until: Instant) -> Result<(u16, Option<String>)> {
    let until = until.min(Instant::now() + WAIT);
    deadline::write_all(&mut stream, format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").as_bytes(), until).context("send the HTTP request before its deadline")?;
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let n = match deadline::read(&mut stream, &mut chunk, until) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => bail!("HTTP response head deadline expired ({} s or the remaining probe budget)", WAIT.as_secs()),
            Err(e) => return Err(e).context("read the answer"),
        };
        ensure!(n > 0, "the connection closed before the answer's head ended");
        head.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut response = httparse::Response::new(&mut headers);
        if response.parse(&head).context("read the head of the answer")?.is_complete() {
            let code = response.code.context("the answer has no status")?;
            let location = response.headers.iter().find(|h| h.name.eq_ignore_ascii_case("location")).map(|h| String::from_utf8_lossy(h.value).into_owned());
            return Ok((code, location));
        }
        ensure!(head.len() < HEAD, "the head of the answer runs past {HEAD} bytes");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// A server on the loopback answering one request with `answer`, and
    /// only a request that spells its Host header as browsers do, as some
    /// gateways answer.
    fn gateway(answer: &'static str) -> String {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..n]);
            }
            if String::from_utf8_lossy(&request).contains("\r\nHost: ") {
                stream.write_all(answer.as_bytes()).unwrap();
            }
            // Held open, as such a gateway holds it.
            thread::sleep(Duration::from_secs(1));
        });
        format!("http://127.0.0.1:{port}/generate_204")
    }

    #[test]
    fn the_page_itself_answers_204() {
        let page = gateway("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(probe(&page, &[]), Reach::Online);
    }

    #[test]
    fn probe_observations_identify_stages_without_network_identifiers() {
        let page = gateway("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let mut events = Vec::new();
        assert_eq!(probe_observed(&page, &[], |event| events.push(event)), Reach::Online);
        assert_eq!(events, [
            ProbeEvent::DnsStarted { servers: 0 },
            ProbeEvent::DnsResolved { addresses: 1 },
            ProbeEvent::TcpConnecting { attempt: 1 },
            ProbeEvent::TcpConnected,
            ProbeEvent::HttpStarted,
            ProbeEvent::HttpStatus { code: 204, redirected: false },
        ]);
    }

    #[test]
    fn a_network_that_wants_a_login_sends_on_to_its_page() {
        let page = gateway("HTTP/1.1 302 Moved Temporarily\r\nCache-Control: no-cache\r\nLocation: http://192.168.64.254:2060/redirect/?pip=192.168.72.76\r\n\r\n");
        let login = probe(&page, &[]);
        assert_eq!(login, Reach::Login(Some("http://192.168.64.254:2060/redirect/?pip=192.168.72.76".into())), "the head is read as it ends, the rest not waited for");
    }

    #[test]
    fn a_page_shown_in_the_pages_stead_is_a_login_and_an_error_is_neither() {
        assert_eq!(judge("p", 200, None), Reach::Login(None));
        assert_eq!(judge("p", 307, Some("http://login".into())), Reach::Login(Some("http://login".into())));
        assert_eq!(judge("http://a/generate_204", 503, None), Reach::Offline("http://a/generate_204 answered 503".into()));
    }

    #[test]
    fn slow_header_fragments_do_not_restart_the_http_wait() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 { return; }
                request.extend_from_slice(&chunk[..n]);
            }
            for byte in b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n" {
                if stream.write_all(&[*byte]).is_err() { return; }
                thread::sleep(Duration::from_millis(150));
            }
        });
        let reach = probe(&format!("http://127.0.0.1:{port}/generate_204"), &[]);
        server.join().unwrap();
        assert!(matches!(reach, Reach::Offline(_)), "a partial head must expire within one HTTP wait: {reach:?}");
    }

    #[test]
    fn http_uses_only_the_remaining_probe_budget() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let at = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            thread::sleep(Duration::from_millis(500));
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
        });
        let uri = format!("http://{at}/generate_204").parse().unwrap();
        let mut events = Vec::new();
        let start = Instant::now();
        let answer = answer_at(&uri, &[Ipv4Addr::LOCALHOST], start + Duration::from_millis(250), &mut |event| events.push(event));
        let elapsed = start.elapsed();
        server.join().unwrap();
        assert!(answer.is_err(), "the HTTP stage must not start a fresh five-second budget: {answer:?}");
        assert!(elapsed < Duration::from_secs(2), "remaining probe budget took {elapsed:?}");
        assert!(events.contains(&ProbeEvent::TcpConnected));
        assert!(events.contains(&ProbeEvent::HttpStarted));
        assert!(!events.iter().any(|event| matches!(event, ProbeEvent::HttpStatus { .. })));
    }

    #[test]
    fn multiple_addresses_share_the_probe_deadline() {
        use std::os::fd::AsRawFd;
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = first.local_addr().unwrap().port();
        let second_ip = Ipv4Addr::new(127, 0, 0, 2);
        let second = TcpListener::bind((second_ip, port)).unwrap();
        // A full accept queue provides a local TCP timeout, without routing
        // external traffic or depending on an unroutable address's behavior.
        assert_eq!(unsafe { libc::listen(first.as_raw_fd(), 0) }, 0);
        assert_eq!(unsafe { libc::listen(second.as_raw_fd(), 0) }, 0);
        let _first_connection = TcpStream::connect(first.local_addr().unwrap()).unwrap();
        let _second_connection = TcpStream::connect(second.local_addr().unwrap()).unwrap();
        let uri = format!("http://127.0.0.1:{port}/generate_204").parse().unwrap();
        let start = Instant::now();
        let answer = answer_at(&uri, &[Ipv4Addr::LOCALHOST, second_ip], start + Duration::from_millis(250), &mut |_| {});
        let elapsed = start.elapsed();
        assert!(answer.is_err());
        assert!(elapsed < Duration::from_secs(2), "each address must spend the same remaining budget, took {elapsed:?}");
    }

    #[test]
    fn nothing_listening_reaches_nothing() {
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let Reach::Offline(why) = probe(&format!("http://127.0.0.1:{port}/generate_204"), &[]) else { panic!("a closed port reaches nothing") };
        assert!(why.contains("could not reach 127.0.0.1"), "{why}");
        assert!(matches!(probe("http://connect.rom.miui.com/generate_204", &[]), Reach::Offline(_)), "a name without a DNS server to ask");
    }
}
