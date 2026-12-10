//! DHCPv4: asking the network for an address, and keeping it.

use anyhow::{Context, Result};
use dhcproto::v4::{DhcpOption, Flags, Message, MessageType, Opcode, OptionCode};
use dhcproto::{Decodable, Encodable};
use std::net::Ipv4Addr;

/// An address the network gave, and what came with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Addr,
    pub mask: Ipv4Addr,
    /// Where what is for other networks goes.
    pub router: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    /// The server that gave it, which is asked first to keep it.
    pub server: Ipv4Addr,
    /// Seconds it lasts; after how many of them its server is asked to keep
    /// it, and after how many any server is.
    pub seconds: u32,
    pub renew: u32,
    pub rebind: u32,
}

/// What a server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// `server` offers `address`.
    Offer { address: Ipv4Addr, server: Ipv4Addr },
    Ack(Lease),
    /// The address asked for is not to be had.
    Nak,
}

/// What every question asks to be told besides the address.
const ASKED: [OptionCode; 6] = [
    OptionCode::SubnetMask,
    OptionCode::Router,
    OptionCode::DomainNameServer,
    OptionCode::AddressLeaseTime,
    OptionCode::Renewal,
    OptionCode::Rebinding,
];

/// How long a lease lasts that does not say, which no server is to send:
/// an hour.
const LEASE_UNSAID: u32 = 3600;

fn question(xid: u32, mac: [u8; 6], kind: MessageType, broadcast: bool, ciaddr: Ipv4Addr) -> Message {
    let unspecified = Ipv4Addr::UNSPECIFIED;
    let mut m = Message::new_with_id(xid, ciaddr, unspecified, unspecified, unspecified, &mac);
    m.set_opcode(Opcode::BootRequest);
    if broadcast {
        m.set_flags(Flags::default().set_broadcast());
    }
    m.opts_mut().insert(DhcpOption::MessageType(kind));
    m.opts_mut().insert(DhcpOption::ParameterRequestList(ASKED.to_vec()));
    m
}

fn bytes(m: &Message) -> Result<Vec<u8>> {
    m.to_vec().context("put a DHCP message together")
}

/// Ask any server for an address. Answers are asked to be broadcast: until
/// it has an address, the interface takes nothing sent to one.
pub fn discover(xid: u32, mac: [u8; 6]) -> Result<Vec<u8>> {
    bytes(&question(xid, mac, MessageType::Discover, true, Ipv4Addr::UNSPECIFIED))
}

/// Take the address `server` offered.
pub fn request(xid: u32, mac: [u8; 6], address: Ipv4Addr, server: Ipv4Addr) -> Result<Vec<u8>> {
    let mut m = question(xid, mac, MessageType::Request, true, Ipv4Addr::UNSPECIFIED);
    m.opts_mut().insert(DhcpOption::RequestedIpAddress(address));
    m.opts_mut().insert(DhcpOption::ServerIdentifier(server));
    bytes(&m)
}

/// Ask to keep `address`, which the interface has: of the server that gave
/// it, sent to it, or of any server, broadcast once that one has not
/// answered in time.
pub fn extend(xid: u32, mac: [u8; 6], address: Ipv4Addr) -> Result<Vec<u8>> {
    bytes(&question(xid, mac, MessageType::Request, false, address))
}

/// What `packet` answers to the question `xid` asked for `mac`; a packet
/// that is no answer to it gives none.
pub fn reply(packet: &[u8], xid: u32, mac: [u8; 6]) -> Option<Reply> {
    let m = Message::from_bytes(packet).ok()?;
    if m.opcode() != Opcode::BootReply || m.xid() != xid || m.chaddr().get(..6) != Some(&mac[..]) {
        return None;
    }
    let opts = m.opts();
    let server = match opts.get(OptionCode::ServerIdentifier) {
        Some(DhcpOption::ServerIdentifier(at)) => *at,
        _ => m.siaddr(),
    };
    match opts.msg_type()? {
        MessageType::Offer => Some(Reply::Offer { address: m.yiaddr(), server }),
        MessageType::Nak => Some(Reply::Nak),
        MessageType::Ack => {
            let seconds = match opts.get(OptionCode::AddressLeaseTime) {
                Some(DhcpOption::AddressLeaseTime(s)) if *s > 0 => *s,
                _ => LEASE_UNSAID,
            };
            // Times a server gives out of order, or of none at all, are
            // taken as the standard shares of the lease instead.
            let renew = match opts.get(OptionCode::Renewal) {
                Some(DhcpOption::Renewal(s)) if *s > 0 && *s < seconds => *s,
                _ => seconds / 2,
            };
            let rebind = match opts.get(OptionCode::Rebinding) {
                Some(DhcpOption::Rebinding(s)) if *s > renew && *s < seconds => *s,
                _ => seconds / 8 * 7,
            };
            let mask = match opts.get(OptionCode::SubnetMask) {
                Some(DhcpOption::SubnetMask(mask)) => *mask,
                _ => natural_mask(m.yiaddr()),
            };
            let router = match opts.get(OptionCode::Router) {
                Some(DhcpOption::Router(routers)) => routers.first().copied(),
                _ => None,
            };
            let dns = match opts.get(OptionCode::DomainNameServer) {
                Some(DhcpOption::DomainNameServer(servers)) => servers.clone(),
                _ => Vec::new(),
            };
            Some(Reply::Ack(Lease { address: m.yiaddr(), mask, router, dns, server, seconds, renew, rebind }))
        }
        _ => None,
    }
}

/// The mask of the class an address is in, for a server that gives none.
fn natural_mask(address: Ipv4Addr) -> Ipv4Addr {
    match address.octets()[0] {
        0..=127 => Ipv4Addr::new(255, 0, 0, 0),
        128..=191 => Ipv4Addr::new(255, 255, 0, 0),
        _ => Ipv4Addr::new(255, 255, 255, 0),
    }
}

#[cfg(target_os = "android")]
pub use client::{obtain, obtain_observed, keep, keep_observed, Event, Kept, Outcome, Phase};

#[cfg(any(target_os = "android", test))]
mod client {
    use super::{discover, extend, reply, request, Lease, Reply};
    use anyhow::{bail, ensure, Context, Result};
    use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode, OptionCode};
    use dhcproto::Decodable;
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
    #[cfg(target_os = "android")]
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[cfg(target_os = "android")]
    const CLIENT_PORT: u16 = 68;
    const SERVER_PORT: u16 = 67;

    /// The question whose replies are currently being considered.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Phase {
        Discover,
        Selecting,
        Renew,
        Rebind,
    }

    /// A bounded progress report, without packet contents or addresses.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Outcome {
        Sent,
        Ignored,
        Accepted,
        TimedOut,
    }

    /// At most a send, the first ignored packet, and a result per try.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Event {
        pub phase: Phase,
        pub outcome: Outcome,
        pub kind: Option<MessageType>,
        pub selected_server_match: Option<bool>,
        pub attempt: u8,
        pub ignored_count: u32,
    }

    /// How long each question waits for its answer, a try after another.
    const WAITS: [u64; 5] = [2, 4, 6, 8, 10];

    /// How often a wait looks whether it is to stop.
    const LOOK: Duration = Duration::from_millis(250);

    /// A socket on the DHCP client port of `interface` alone.
    #[cfg(target_os = "android")]
    fn socket(interface: &str) -> Result<UdpSocket> {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("make a DHCP socket");
        }
        let s: UdpSocket = unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) };
        let on: libc::c_int = 1;
        let set = |level, name, value: *const libc::c_void, len| {
            if unsafe { libc::setsockopt(s.as_raw_fd(), level, name, value, len) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        set(libc::SOL_SOCKET, libc::SO_REUSEADDR, (&on as *const libc::c_int).cast(), len).context("share the DHCP port")?;
        set(libc::SOL_SOCKET, libc::SO_BROADCAST, (&on as *const libc::c_int).cast(), len).context("let the DHCP socket broadcast")?;
        set(libc::SOL_SOCKET, libc::SO_BINDTODEVICE, interface.as_ptr().cast(), interface.len() as libc::socklen_t)
            .with_context(|| format!("keep the DHCP socket to {interface}"))?;
        let at = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: CLIENT_PORT.to_be(),
            sin_addr: libc::in_addr { s_addr: 0 },
            sin_zero: [0; 8],
        };
        let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        if unsafe { libc::bind(s.as_raw_fd(), (&at as *const libc::sockaddr_in).cast(), len) } != 0 {
            return Err(std::io::Error::last_os_error()).context("take the DHCP client port");
        }
        s.set_read_timeout(Some(LOOK)).context("time the DHCP socket")?;
        Ok(s)
    }

    /// A transaction's number, different from one question to the next.
    fn xid() -> u32 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        now.subsec_nanos() ^ (now.as_secs() as u32).rotate_left(13) ^ std::process::id()
    }

    /// The phase and identities are taken from the actual outbound packet.
    struct Expected {
        phase: Phase,
        address: Option<Ipv4Addr>,
        server: Option<Ipv4Addr>,
    }

    fn unicast(address: Ipv4Addr) -> bool {
        let first = address.octets()[0];
        first > 0 && first < 224 && !address.is_broadcast()
    }

    fn lease_address(address: Ipv4Addr) -> bool {
        unicast(address) && !address.is_loopback()
    }

    fn server(message: &Message) -> Ipv4Addr {
        match message.opts().get(OptionCode::ServerIdentifier) {
            Some(DhcpOption::ServerIdentifier(address)) => *address,
            _ => message.siaddr(),
        }
    }

    impl Expected {
        fn question(packet: &[u8], to: SocketAddrV4) -> Result<Self> {
            let message = Message::from_bytes(packet).context("read the outgoing DHCP question")?;
            ensure!(message.opcode() == Opcode::BootRequest, "a DHCP question must be a request");
            let opts = message.opts();
            match opts.msg_type() {
                Some(MessageType::Discover) => Ok(Self { phase: Phase::Discover, address: None, server: None }),
                Some(MessageType::Request) if message.ciaddr().is_unspecified() => {
                    let Some(DhcpOption::RequestedIpAddress(address)) = opts.get(OptionCode::RequestedIpAddress) else {
                        bail!("a selecting DHCP request must name its offered address");
                    };
                    let Some(DhcpOption::ServerIdentifier(server)) = opts.get(OptionCode::ServerIdentifier) else {
                        bail!("a selecting DHCP request must name its chosen server");
                    };
                    ensure!(lease_address(*address) && unicast(*server), "an offered DHCP address and server must be unicast");
                    Ok(Self { phase: Phase::Selecting, address: Some(*address), server: Some(*server) })
                }
                Some(MessageType::Request) => {
                    ensure!(lease_address(message.ciaddr()), "a renewing DHCP request must name its current address");
                    let anyone = to.ip().is_broadcast();
                    ensure!(anyone || unicast(*to.ip()), "a DHCP renewal must name its server");
                    Ok(Self {
                        phase: if anyone { Phase::Rebind } else { Phase::Renew },
                        address: Some(message.ciaddr()),
                        server: if anyone { None } else { Some(*to.ip()) },
                    })
                }
                _ => bail!("not a DHCP discover or request"),
            }
        }

        fn accepts(&self, message: &Message, answer: &Reply) -> bool {
            let server = server(message);
            if !unicast(server) || self.server.is_some_and(|chosen| server != chosen) {
                return false;
            }
            match (self.phase, answer) {
                (Phase::Discover, Reply::Offer { address, .. }) => lease_address(*address),
                (Phase::Selecting | Phase::Renew | Phase::Rebind, Reply::Ack(lease)) => {
                    lease_address(lease.address) && Some(lease.address) == self.address
                }
                (Phase::Selecting | Phase::Renew | Phase::Rebind, Reply::Nak) => true,
                _ => false,
            }
        }
    }

    fn running(stop: &AtomicBool) -> Result<()> {
        if stop.load(Ordering::Relaxed) {
            bail!(crate::Stopped);
        }
        Ok(())
    }

    /// Keep the original replay seam; production also uses the observed loop.
    #[cfg(test)]
    fn exchange(s: &UdpSocket, to: SocketAddrV4, question: &[u8], xid: u32, mac: [u8; 6], stop: &AtomicBool) -> Result<Option<Reply>> {
        exchange_observed(s, to, question, xid, mac, stop, &mut |_| {})
    }

    fn exchange_observed(s: &UdpSocket, to: SocketAddrV4, question: &[u8], xid: u32, mac: [u8; 6], stop: &AtomicBool, observe: &mut impl FnMut(Event)) -> Result<Option<Reply>> {
        exchange_waiting(s, to, question, (xid, mac), stop, &WAITS.map(Duration::from_secs), observe)
    }

    /// `waits` is the clock seam; the production caller always passes WAITS.
    fn exchange_waiting(s: &UdpSocket, to: SocketAddrV4, question: &[u8], transaction: (u32, [u8; 6]), stop: &AtomicBool, waits: &[Duration], observe: &mut impl FnMut(Event)) -> Result<Option<Reply>> {
        running(stop)?;
        let expected = Expected::question(question, to)?;
        let (xid, mac) = transaction;
        let mut buf = [0u8; 1500];
        let mut ignored_count = 0u32;
        for (attempt, wait) in waits.iter().enumerate() {
            running(stop)?;
            s.send_to(question, to).context("send a DHCP question")?;
            let until = Instant::now() + *wait;
            let event = |outcome, kind, selected_server_match, ignored_count| Event {
                phase: expected.phase, outcome, kind, selected_server_match,
                attempt: (attempt + 1) as u8, ignored_count,
            };
            observe(event(Outcome::Sent, None, None, ignored_count));
            let mut said_ignored = false;
            loop {
                running(stop)?;
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                s.set_read_timeout(Some(left.min(LOOK))).context("time the DHCP answer")?;
                match s.recv(&mut buf) {
                    Ok(n) => {
                        running(stop)?;
                        if Instant::now() >= until {
                            break;
                        }
                        let message = Message::from_bytes(&buf[..n]).ok();
                        let kind = message.as_ref().and_then(|message| message.opts().msg_type());
                        let selected_server_match = message.as_ref().and_then(|message| {
                            expected.server.map(|chosen| chosen == server(message))
                        });
                        if let (Some(message), Some(answer)) = (message.as_ref(), reply(&buf[..n], xid, mac))
                            && expected.accepts(message, &answer)
                        {
                            observe(event(Outcome::Accepted, kind, selected_server_match, ignored_count));
                            running(stop)?;
                            return Ok(Some(answer));
                        }
                        ignored_count = ignored_count.saturating_add(1);
                        if !said_ignored {
                            observe(event(Outcome::Ignored, kind, selected_server_match, ignored_count));
                            said_ignored = true;
                        }
                    }
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                    Err(e) => return Err(e).context("read a DHCP answer"),
                }
            }
            observe(event(Outcome::TimedOut, None, None, ignored_count));
        }
        running(stop)?;
        Ok(None)
    }

    fn broadcast() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::BROADCAST, SERVER_PORT)
    }

    /// Ask the network on `interface` for an address: an offer, then the
    /// offer taken. A server that takes back what it offered is asked
    /// again from the start.
    #[cfg(target_os = "android")]
    pub fn obtain(interface: &str, mac: [u8; 6], stop: &AtomicBool) -> Result<Lease> {
        obtain_observed(interface, mac, stop, |_| {})
    }

    /// Obtain a lease, reporting only bounded, address-free progress.
    #[cfg(target_os = "android")]
    pub fn obtain_observed(interface: &str, mac: [u8; 6], stop: &AtomicBool, mut observe: impl FnMut(Event)) -> Result<Lease> {
        running(stop)?;
        let s = socket(interface)?;
        obtain_on(&s, broadcast(), mac, stop, &mut observe)
    }

    fn obtain_on(s: &UdpSocket, to: SocketAddrV4, mac: [u8; 6], stop: &AtomicBool, observe: &mut impl FnMut(Event)) -> Result<Lease> {
        for _ in 0..3 {
            running(stop)?;
            let id = xid();
            let (address, server) = match exchange_observed(s, to, &discover(id, mac)?, id, mac, stop, observe)? {
                Some(Reply::Offer { address, server }) => (address, server),
                Some(_) => bail!("a DHCP discovery returned an unexpected reply"),
                None => bail!("no DHCP server offered an address"),
            };
            match exchange_observed(s, to, &request(id, mac, address, server)?, id, mac, stop, observe)? {
                Some(Reply::Ack(lease)) => return Ok(lease),
                Some(Reply::Nak) => continue,
                Some(Reply::Offer { .. }) => bail!("a DHCP request returned an offer instead of an acknowledgement"),
                None => bail!("the DHCP server at {server} did not give the address it offered"),
            }
        }
        bail!("the DHCP server kept taking back the address it offered")
    }

    /// How asking to keep a lease went.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Kept {
        #[expect(clippy::enum_variant_names, reason = "Keep the existing lease-renewal result name")]
        Kept(Lease),
        /// The server says the address is no longer to be had.
        Refused,
        /// No server answered.
        Unanswered,
    }

    /// Ask to keep `lease`: of the server that gave it, or, `anyone`, of
    /// any server.
    #[cfg(target_os = "android")]
    pub fn keep(interface: &str, mac: [u8; 6], lease: &Lease, anyone: bool, stop: &AtomicBool) -> Result<Kept> {
        keep_observed(interface, mac, lease, anyone, stop, |_| {})
    }

    /// Keep a lease with the same bounded progress reports as obtaining it.
    #[cfg(target_os = "android")]
    pub fn keep_observed(interface: &str, mac: [u8; 6], lease: &Lease, anyone: bool, stop: &AtomicBool, mut observe: impl FnMut(Event)) -> Result<Kept> {
        running(stop)?;
        let s = socket(interface)?;
        let to = if anyone { broadcast() } else { SocketAddrV4::new(lease.server, SERVER_PORT) };
        keep_on(&s, to, mac, lease, stop, &mut observe)
    }

    fn keep_on(s: &UdpSocket, to: SocketAddrV4, mac: [u8; 6], lease: &Lease, stop: &AtomicBool, observe: &mut impl FnMut(Event)) -> Result<Kept> {
        let id = xid();
        Ok(match exchange_observed(s, to, &extend(id, mac, lease.address)?, id, mac, stop, observe)? {
            Some(Reply::Ack(kept)) => Kept::Kept(kept),
            Some(Reply::Nak) => Kept::Refused,
            Some(Reply::Offer { .. }) => bail!("a DHCP renewal returned an offer instead of an acknowledgement"),
            None => Kept::Unanswered,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};
        use dhcproto::Encodable;
        use std::thread;

        const ID: u32 = 0x11223344;
        const MAC: [u8; 6] = [2, 0, 0, 0, 0, 4];
        const SERVER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
        const OTHER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
        const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 23);

        fn packet(kind: MessageType, server: Ipv4Addr) -> Vec<u8> {
            message(kind, ID, server, ADDRESS)
        }

        fn message(kind: MessageType, xid: u32, server: Ipv4Addr, address: Ipv4Addr) -> Vec<u8> {
            let mut m = Message::new_with_id(xid, Ipv4Addr::UNSPECIFIED, address,
                server, Ipv4Addr::UNSPECIFIED, &MAC);
            m.set_opcode(Opcode::BootReply);
            m.opts_mut().insert(DhcpOption::MessageType(kind));
            m.opts_mut().insert(DhcpOption::ServerIdentifier(server));
            m.to_vec().unwrap()
        }

        fn run(question: Vec<u8>, packets: Vec<Vec<u8>>) -> Reply {
            let server = UdpSocket::bind("127.0.0.1:0").unwrap();
            server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let destination = match server.local_addr().unwrap() {
                std::net::SocketAddr::V4(at) => at, _ => unreachable!(),
            };
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client.set_read_timeout(Some(LOOK)).unwrap();
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (length, peer) = server.recv_from(&mut buffer).unwrap();
                assert!(length > 0);
                for packet in packets { server.send_to(&packet, peer).unwrap(); }
            });
            let answer = exchange(&client, destination, &question, ID, MAC, &AtomicBool::new(false));
            responder.join().unwrap();
            answer.unwrap().expect("the synthetic server sent replies")
        }

        #[test]
        fn clean_request_ack_is_accepted() {
            assert!(matches!(run(request(ID, MAC, ADDRESS, SERVER).unwrap(),
                vec![packet(MessageType::Ack, SERVER)]), Reply::Ack(_)));
        }

        #[test]
        fn genuine_request_nak_is_not_hidden() {
            assert_eq!(run(request(ID, MAC, ADDRESS, SERVER).unwrap(),
                vec![packet(MessageType::Nak, SERVER)]), Reply::Nak);
        }

        #[test]
        fn requesting_ignores_duplicate_offer_before_ack() {
            let answer = run(request(ID, MAC, ADDRESS, SERVER).unwrap(),
                vec![packet(MessageType::Offer, SERVER), packet(MessageType::Ack, SERVER)]);
            assert!(matches!(answer, Reply::Ack(_)),
                "REQUEST accepted a delayed OFFER as its answer instead of awaiting ACK: {answer:?}");
        }

        #[test]
        fn discovering_ignores_stale_ack_before_offer() {
            let answer = run(discover(ID, MAC).unwrap(),
                vec![packet(MessageType::Ack, SERVER), packet(MessageType::Offer, SERVER)]);
            assert!(matches!(answer, Reply::Offer { .. }),
                "DISCOVER accepted stale ACK as its answer instead of awaiting OFFER: {answer:?}");
        }

        #[test]
        fn requesting_ignores_ack_from_unselected_server() {
            let answer = run(request(ID, MAC, ADDRESS, SERVER).unwrap(),
                vec![packet(MessageType::Ack, OTHER), packet(MessageType::Ack, SERVER)]);
            assert!(matches!(answer, Reply::Ack(ref lease) if lease.server == SERVER),
                "REQUEST accepted an ACK from a server it did not select: {answer:?}");
        }

        #[test]
        fn a_selected_servers_nak_with_no_assigned_address_is_not_hidden() {
            assert_eq!(run(request(ID, MAC, ADDRESS, SERVER).unwrap(),
                vec![message(MessageType::Nak, ID, SERVER, Ipv4Addr::UNSPECIFIED)]), Reply::Nak);
        }

        #[test]
        fn requesting_ignores_unrelated_and_malformed_packets() {
            let mut wrong_client = packet(MessageType::Ack, SERVER);
            wrong_client[28] ^= 1; // BOOTP chaddr, not an option or transaction.
            let answer = run(request(ID, MAC, ADDRESS, SERVER).unwrap(), vec![
                b"not a DHCP packet".to_vec(),
                message(MessageType::Ack, ID + 1, SERVER, ADDRESS),
                wrong_client,
                packet(MessageType::Ack, SERVER),
            ]);
            assert!(matches!(answer, Reply::Ack(ref lease) if lease.address == ADDRESS));
        }

        #[test]
        fn requesting_ignores_nak_from_unselected_server() {
            let answer = run(request(ID, MAC, ADDRESS, SERVER).unwrap(),
                vec![packet(MessageType::Nak, OTHER), packet(MessageType::Ack, SERVER)]);
            assert!(matches!(answer, Reply::Ack(ref lease) if lease.server == SERVER));
        }

        #[test]
        fn requesting_ignores_ack_for_another_or_invalid_address() {
            for address in [OTHER, Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST,
                Ipv4Addr::new(224, 0, 0, 1), Ipv4Addr::LOCALHOST]
            {
                let answer = run(request(ID, MAC, ADDRESS, SERVER).unwrap(), vec![
                    message(MessageType::Ack, ID, SERVER, address), packet(MessageType::Ack, SERVER),
                ]);
                assert!(matches!(answer, Reply::Ack(ref lease) if lease.address == ADDRESS));
            }
        }

        #[test]
        fn discovering_ignores_nak_and_invalid_offers() {
            let answer = run(discover(ID, MAC).unwrap(), vec![
                packet(MessageType::Nak, SERVER),
                message(MessageType::Offer, ID, SERVER, Ipv4Addr::UNSPECIFIED),
                message(MessageType::Offer, ID, SERVER, Ipv4Addr::LOCALHOST),
                packet(MessageType::Offer, Ipv4Addr::UNSPECIFIED),
                packet(MessageType::Offer, Ipv4Addr::new(224, 0, 0, 1)),
                packet(MessageType::Offer, SERVER),
            ]);
            assert_eq!(answer, Reply::Offer { address: ADDRESS, server: SERVER });
        }

        #[test]
        fn renewing_ignores_foreign_ack_nak_and_offer_before_its_server_ack() {
            let answer = run(extend(ID, MAC, ADDRESS).unwrap(), vec![
                packet(MessageType::Ack, OTHER), packet(MessageType::Nak, OTHER),
                packet(MessageType::Offer, Ipv4Addr::LOCALHOST),
                packet(MessageType::Ack, Ipv4Addr::LOCALHOST),
            ]);
            assert!(matches!(answer, Reply::Ack(ref lease) if lease.server == Ipv4Addr::LOCALHOST));
        }

        #[test]
        fn renewing_preserves_a_nak_from_its_server() {
            assert_eq!(run(extend(ID, MAC, ADDRESS).unwrap(),
                vec![packet(MessageType::Nak, Ipv4Addr::LOCALHOST)]), Reply::Nak);
        }

        #[test]
        fn rebinding_accepts_another_server_without_changing_the_address() {
            // Exercise the policy used by the real receive loop without a
            // broadcast on any host interface.
            let expected = Expected::question(&extend(ID, MAC, ADDRESS).unwrap(), broadcast()).unwrap();
            assert_eq!(expected.phase, Phase::Rebind);
            for kind in [MessageType::Ack, MessageType::Nak] {
                let raw = packet(kind, OTHER);
                let message = Message::from_bytes(&raw).unwrap();
                assert!(expected.accepts(&message, &reply(&raw, ID, MAC).unwrap()));
            }
            for (server, address) in [(OTHER, Ipv4Addr::UNSPECIFIED), (OTHER, SERVER),
                (Ipv4Addr::UNSPECIFIED, ADDRESS), (Ipv4Addr::BROADCAST, ADDRESS)]
            {
                let raw = message(MessageType::Ack, ID, server, address);
                let parsed = Message::from_bytes(&raw).unwrap();
                assert!(!expected.accepts(&parsed, &reply(&raw, ID, MAC).unwrap()));
            }
        }

        fn sockets() -> (UdpSocket, UdpSocket, SocketAddrV4) {
            let server = UdpSocket::bind("127.0.0.1:0").unwrap();
            server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let destination = match server.local_addr().unwrap() {
                std::net::SocketAddr::V4(at) => at, _ => unreachable!(),
            };
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client.set_read_timeout(Some(LOOK)).unwrap();
            (server, client, destination)
        }

        #[test]
        fn cancelled_exchange_sends_no_first_packet() {
            let (server, client, destination) = sockets();
            server.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            let result = exchange(&client, destination, &discover(ID, MAC).unwrap(), ID, MAC, &AtomicBool::new(true));
            let mut buffer = [0u8; 1500];
            let received = server.recv(&mut buffer);
            assert!(result.unwrap_err().is::<crate::Stopped>());
            assert!(matches!(received.unwrap_err().kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
        }

        #[test]
        fn a_stop_raised_with_a_reply_prevents_success() {
            use std::sync::Arc;
            let (server, client, destination) = sockets();
            let stop = Arc::new(AtomicBool::new(false));
            let server_stop = stop.clone();
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (_, peer) = server.recv_from(&mut buffer).unwrap();
                server_stop.store(true, Ordering::Relaxed);
                server.send_to(&packet(MessageType::Ack, SERVER), peer).unwrap();
            });
            let result = exchange(&client, destination, &request(ID, MAC, ADDRESS, SERVER).unwrap(), ID, MAC, &stop);
            let joined = responder.join();
            assert!(joined.is_ok());
            assert!(result.unwrap_err().is::<crate::Stopped>());
        }

        #[test]
        fn a_stop_raised_by_the_reply_observer_prevents_success() {
            let (server, client, destination) = sockets();
            let stop = AtomicBool::new(false);
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (_, peer) = server.recv_from(&mut buffer).unwrap();
                server.send_to(&packet(MessageType::Ack, SERVER), peer).unwrap();
            });
            let mut accepted = false;
            let result = exchange_observed(&client, destination, &request(ID, MAC, ADDRESS, SERVER).unwrap(), ID, MAC, &stop,
                &mut |event| {
                    if event.outcome == Outcome::Accepted {
                        accepted = true;
                        stop.store(true, Ordering::Relaxed);
                    }
                });
            let joined = responder.join();
            assert!(joined.is_ok());
            assert!(accepted);
            assert!(result.unwrap_err().is::<crate::Stopped>());
        }

        #[test]
        fn ignored_packets_do_not_restart_deadlines_or_expand_the_retry_budget() {
            use std::sync::Arc;
            let (server, client, destination) = sockets();
            let done = Arc::new(AtomicBool::new(false));
            let noise_active = Arc::new(AtomicBool::new(true));
            let (server_done, server_active) = (done.clone(), noise_active.clone());
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (_, peer) = server.recv_from(&mut buffer).unwrap();
                let end = Instant::now() + Duration::from_secs(2);
                while !server_done.load(Ordering::Relaxed) && Instant::now() < end {
                    server.send_to(&packet(MessageType::Offer, SERVER), peer).unwrap();
                    thread::sleep(Duration::from_millis(1));
                }
                server_active.store(false, Ordering::Relaxed);
            });
            let mut events = Vec::new();
            let mut retried_during_noise = false;
            let result = exchange_waiting(&client, destination, &request(ID, MAC, ADDRESS, SERVER).unwrap(),
                (ID, MAC), &AtomicBool::new(false), &[Duration::from_millis(30); 2], &mut |event| {
                    if event.outcome == Outcome::Sent && event.attempt == 2 {
                        retried_during_noise = noise_active.load(Ordering::Relaxed);
                    }
                    events.push(event);
                });
            done.store(true, Ordering::Relaxed);
            let joined = responder.join();
            assert!(joined.is_ok());
            assert_eq!(result.unwrap(), None);
            assert!(retried_during_noise, "ignored packets must not move the first retry past the noise");
            assert_eq!(events.iter().filter(|event| event.outcome == Outcome::Sent).count(), 2);
            assert_eq!(events.iter().filter(|event| event.outcome == Outcome::TimedOut).count(), 2);
            assert!(events.iter().all(|event| event.attempt <= 2));
            assert!(events.last().unwrap().ignored_count > 0, "the server's noise was actually received");
            assert!(events.len() <= 6, "at most three events per try");
        }

        #[test]
        fn ignored_packet_events_are_bounded_and_contain_no_address_or_packet() {
            let (server, client, destination) = sockets();
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (_, peer) = server.recv_from(&mut buffer).unwrap();
                for _ in 0..16 {
                    server.send_to(&packet(MessageType::Offer, OTHER), peer).unwrap();
                }
                server.send_to(&packet(MessageType::Ack, SERVER), peer).unwrap();
            });
            let mut events = Vec::new();
            let result = exchange_observed(&client, destination, &request(ID, MAC, ADDRESS, SERVER).unwrap(), ID, MAC,
                &AtomicBool::new(false), &mut |event| events.push(event));
            let joined = responder.join();
            assert!(joined.is_ok());
            assert!(matches!(result.unwrap(), Some(Reply::Ack(_))));
            assert_eq!(events.len(), 3);
            assert_eq!((events[1].outcome, events[1].kind, events[1].selected_server_match),
                (Outcome::Ignored, Some(MessageType::Offer), Some(false)));
            assert_eq!((events[2].outcome, events[2].ignored_count), (Outcome::Accepted, 16));
            let rendered = format!("{events:?}");
            for private in [SERVER.to_string(), OTHER.to_string(), ADDRESS.to_string(), format!("{MAC:?}")] {
                assert!(!rendered.contains(&private));
            }
        }

        #[test]
        fn obtaining_uses_the_real_two_stage_caller_despite_stale_and_foreign_replies() {
            let (server, client, destination) = sockets();
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (n, peer) = server.recv_from(&mut buffer).unwrap();
                let first = Message::from_bytes(&buffer[..n]).unwrap();
                assert_eq!(first.opts().msg_type(), Some(MessageType::Discover));
                for kind in [MessageType::Ack, MessageType::Offer] {
                    server.send_to(&message(kind, first.xid(), SERVER, ADDRESS), peer).unwrap();
                }
                let (n, peer) = server.recv_from(&mut buffer).unwrap();
                let selected = Message::from_bytes(&buffer[..n]).unwrap();
                assert_eq!(selected.opts().msg_type(), Some(MessageType::Request));
                assert_eq!(selected.xid(), first.xid());
                for (kind, from) in [(MessageType::Nak, OTHER), (MessageType::Offer, SERVER), (MessageType::Ack, SERVER)] {
                    server.send_to(&message(kind, selected.xid(), from, ADDRESS), peer).unwrap();
                }
            });
            let mut events = Vec::new();
            let result = obtain_on(&client, destination, MAC, &AtomicBool::new(false), &mut |event| events.push(event));
            let joined = responder.join();
            assert!(joined.is_ok());
            let lease = result.unwrap();
            assert_eq!((lease.address, lease.server), (ADDRESS, SERVER));
            let accepted: Vec<_> = events.iter().filter(|event| event.outcome == Outcome::Accepted)
                .map(|event| (event.phase, event.kind)).collect();
            assert_eq!(accepted, [(Phase::Discover, Some(MessageType::Offer)), (Phase::Selecting, Some(MessageType::Ack))]);
            assert_eq!(events.iter().filter(|event| event.outcome == Outcome::Sent).count(), 2);
        }

        #[test]
        fn obtaining_preserves_genuine_nak_and_the_three_round_limit() {
            let (server, client, destination) = sockets();
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                for _ in 0..3 {
                    for (question_kind, answer_kind) in [(MessageType::Discover, MessageType::Offer), (MessageType::Request, MessageType::Nak)] {
                        let (n, peer) = server.recv_from(&mut buffer).unwrap();
                        let question = Message::from_bytes(&buffer[..n]).unwrap();
                        assert_eq!(question.opts().msg_type(), Some(question_kind));
                        server.send_to(&message(answer_kind, question.xid(), SERVER, ADDRESS), peer).unwrap();
                    }
                }
            });
            let mut events = Vec::new();
            let result = obtain_on(&client, destination, MAC, &AtomicBool::new(false), &mut |event| events.push(event));
            let joined = responder.join();
            assert!(joined.is_ok());
            assert!(result.unwrap_err().to_string().contains("kept taking back"));
            assert_eq!(events.iter().filter(|event| event.outcome == Outcome::Accepted && event.kind == Some(MessageType::Nak)).count(), 3);
        }

        fn kept_after(kinds: Vec<(MessageType, Ipv4Addr)>) -> (Kept, Vec<Event>) {
            let (server, client, destination) = sockets();
            let raw = packet(MessageType::Ack, Ipv4Addr::LOCALHOST);
            let Reply::Ack(lease) = reply(&raw, ID, MAC).unwrap() else { unreachable!() };
            let responder = thread::spawn(move || {
                let mut buffer = [0u8; 1500];
                let (n, peer) = server.recv_from(&mut buffer).unwrap();
                let question = Message::from_bytes(&buffer[..n]).unwrap();
                assert_eq!(question.ciaddr(), ADDRESS);
                for (kind, from) in kinds {
                    server.send_to(&message(kind, question.xid(), from, ADDRESS), peer).unwrap();
                }
            });
            let mut events = Vec::new();
            let result = keep_on(&client, destination, MAC, &lease, &AtomicBool::new(false), &mut |event| events.push(event));
            let joined = responder.join();
            assert!(joined.is_ok());
            (result.unwrap(), events)
        }

        #[test]
        fn keeping_does_not_turn_a_foreign_nak_or_delayed_offer_into_refusal() {
            let (kept, events) = kept_after(vec![(MessageType::Nak, OTHER),
                (MessageType::Offer, Ipv4Addr::LOCALHOST), (MessageType::Ack, Ipv4Addr::LOCALHOST)]);
            assert!(matches!(kept, Kept::Kept(_)));
            assert_eq!(events.last().unwrap().ignored_count, 2);
            assert!(events.iter().all(|event| event.phase == Phase::Renew));
        }

        #[test]
        fn keeping_preserves_the_selected_servers_nak_as_refused() {
            let (kept, events) = kept_after(vec![(MessageType::Nak, Ipv4Addr::LOCALHOST)]);
            assert_eq!(kept, Kept::Refused);
            assert_eq!(events.last().unwrap().kind, Some(MessageType::Nak));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x04];

    /// What a home router answers, put together as one would.
    fn answer(kind: MessageType, xid: u32, mac: [u8; 6], with: &[DhcpOption]) -> Vec<u8> {
        let server = Ipv4Addr::new(192, 168, 1, 1);
        let mut m = Message::new_with_id(xid, Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(192, 168, 1, 23), server, Ipv4Addr::UNSPECIFIED, &mac);
        m.set_opcode(Opcode::BootReply);
        m.opts_mut().insert(DhcpOption::MessageType(kind));
        m.opts_mut().insert(DhcpOption::ServerIdentifier(server));
        for option in with {
            m.opts_mut().insert(option.clone());
        }
        m.to_vec().unwrap()
    }

    #[test]
    fn questions_say_who_asks_and_what_they_want() {
        let asked = Message::from_bytes(&discover(7, MAC).unwrap()).unwrap();
        assert_eq!((asked.opcode(), asked.xid(), &asked.chaddr()[..6]), (Opcode::BootRequest, 7, &MAC[..]));
        assert!(asked.flags().broadcast(), "answers come broadcast before the interface has an address");
        assert_eq!(asked.opts().msg_type(), Some(MessageType::Discover));
        let taken = Message::from_bytes(&request(7, MAC, Ipv4Addr::new(192, 168, 1, 23), Ipv4Addr::new(192, 168, 1, 1)).unwrap()).unwrap();
        assert_eq!(taken.opts().get(OptionCode::RequestedIpAddress), Some(&DhcpOption::RequestedIpAddress(Ipv4Addr::new(192, 168, 1, 23))));
        assert_eq!(taken.opts().get(OptionCode::ServerIdentifier), Some(&DhcpOption::ServerIdentifier(Ipv4Addr::new(192, 168, 1, 1))));
        let kept = Message::from_bytes(&extend(8, MAC, Ipv4Addr::new(192, 168, 1, 23)).unwrap()).unwrap();
        assert_eq!(kept.ciaddr(), Ipv4Addr::new(192, 168, 1, 23));
        assert!(!kept.flags().broadcast(), "an interface with an address takes answers sent to it");
        assert_eq!(kept.opts().get(OptionCode::ServerIdentifier), None);
    }

    #[test]
    fn an_answer_gives_the_lease_and_what_came_with_it() {
        let offer = answer(MessageType::Offer, 7, MAC, &[]);
        assert_eq!(reply(&offer, 7, MAC), Some(Reply::Offer { address: Ipv4Addr::new(192, 168, 1, 23), server: Ipv4Addr::new(192, 168, 1, 1) }));
        let ack = answer(MessageType::Ack, 7, MAC, &[
            DhcpOption::SubnetMask(Ipv4Addr::new(255, 255, 255, 0)),
            DhcpOption::Router(vec![Ipv4Addr::new(192, 168, 1, 1)]),
            DhcpOption::DomainNameServer(vec![Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(114, 114, 114, 114)]),
            DhcpOption::AddressLeaseTime(86400),
        ]);
        let Some(Reply::Ack(lease)) = reply(&ack, 7, MAC) else { panic!("an ACK gives a lease") };
        assert_eq!(lease.address, Ipv4Addr::new(192, 168, 1, 23));
        assert_eq!(lease.router, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(lease.dns.len(), 2);
        assert_eq!((lease.seconds, lease.renew, lease.rebind), (86400, 43200, 75600), "times not said are the standard shares");
        let bare = answer(MessageType::Ack, 7, MAC, &[]);
        let Some(Reply::Ack(lease)) = reply(&bare, 7, MAC) else { panic!() };
        assert_eq!((lease.mask, lease.router, lease.seconds), (Ipv4Addr::new(255, 255, 255, 0), None, LEASE_UNSAID));
        let zero = answer(MessageType::Ack, 7, MAC, &[DhcpOption::AddressLeaseTime(7200), DhcpOption::Renewal(0), DhcpOption::Rebinding(0)]);
        let Some(Reply::Ack(lease)) = reply(&zero, 7, MAC) else { panic!() };
        assert_eq!((lease.renew, lease.rebind), (3600, 6300), "times of zero are the standard shares");
        let late = answer(MessageType::Ack, 7, MAC, &[DhcpOption::AddressLeaseTime(600), DhcpOption::Renewal(900), DhcpOption::Rebinding(200)]);
        let Some(Reply::Ack(lease)) = reply(&late, 7, MAC) else { panic!() };
        assert_eq!((lease.renew, lease.rebind), (300, 525), "and so are times past the lease's end or out of order");
        let none = answer(MessageType::Ack, 7, MAC, &[DhcpOption::AddressLeaseTime(0)]);
        let Some(Reply::Ack(lease)) = reply(&none, 7, MAC) else { panic!() };
        assert_eq!(lease.seconds, LEASE_UNSAID, "a lease of no time is taken as one that does not say");
        assert_eq!(reply(&answer(MessageType::Nak, 7, MAC, &[]), 7, MAC), Some(Reply::Nak));
    }

    #[test]
    fn answers_to_others_are_not_taken() {
        assert_eq!(reply(&answer(MessageType::Offer, 8, MAC, &[]), 7, MAC), None, "another transaction");
        assert_eq!(reply(&answer(MessageType::Offer, 7, [0; 6], &[]), 7, MAC), None, "another client");
        assert_eq!(reply(&discover(7, MAC).unwrap(), 7, MAC), None, "a question");
        assert_eq!(reply(b"not dhcp", 7, MAC), None);
    }
}
