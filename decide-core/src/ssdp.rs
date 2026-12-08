//! Announces the controller on the local network with the [Simple Service
//! Discovery Protocol](https://datatracker.ietf.org/doc/html/draft-cai-ssdp-v1-03).
//!
//! The controller multicasts `ssdp:alive` notifications to 239.255.255.250:1900
//! and answers `ssdp:discover` searches for its service type. Monitors such as
//! `birbsitter` use these to keep track of which controllers are running.
//!
//! Each `ssdp:alive` and search reply names the controller's host in a `HOSTNAME`
//! header and its build in the standard `SERVER` header, so people can tell which
//! box and which version a monitor is reporting on.
//!
//! A controller that shuts down cleanly sends `ssdp:byebye`. One that fails sends
//! nothing, so its advertisement expires and monitors can report the failure.
use anyhow::Context;
use nix::sys::socket::LinkAddr;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{net::UdpSocket, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const SSDP_MCAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const SSDP_ADDR: SocketAddrV4 = SocketAddrV4::new(SSDP_MCAST, SSDP_PORT);
/// The service type the controller advertises and answers searches for.
const SERVICE_TYPE: &str = "meliza.org:decide";

/// How often the controller sends `ssdp:alive`.
pub const NOTIFY_INTERVAL: Duration = Duration::from_secs(30);
/// How long monitors may cache an advertisement. More than twice the notify
/// interval, so one lost notification does not make the controller look dead.
const MAX_AGE: u64 = NOTIFY_INTERVAL.as_secs() * 2 + 10;

/// The network interface the controller is advertised on.
#[derive(Debug, Clone, Copy)]
pub struct Interface {
    pub addr: Ipv4Addr,
    pub mac: LinkAddr,
}

impl Interface {
    /// Finds the IPv4 and MAC addresses of the named interface, or if `name` is
    /// None, of the first interface that is neither loopback nor link-local.
    pub fn find(name: Option<&str>) -> anyhow::Result<Self> {
        let described = name.map_or("a non-loopback interface".into(), |n| format!("{:?}", n));
        let (ifname, addr) = nix::ifaddrs::getifaddrs()?
            .filter_map(|ifaddr| {
                let addr = ifaddr.address?.as_sockaddr_in()?.ip();
                let wanted = match name {
                    Some(name) => ifaddr.interface_name == name,
                    None => !addr.is_loopback() && !addr.is_link_local(),
                };
                wanted.then_some((ifaddr.interface_name, addr))
            })
            .next()
            .with_context(|| format!("could not find an IPv4 address for {}", described))?;
        let mac = nix::ifaddrs::getifaddrs()?
            .filter(|ifaddr| ifaddr.interface_name == ifname)
            .find_map(|ifaddr| ifaddr.address?.as_link_addr().copied())
            .with_context(|| format!("could not find a MAC address for {:?}", ifname))?;
        Ok(Self { addr, mac })
    }

    /// Unique service name. birbsitter expects a `uuid:` prefix.
    fn usn(&self) -> String {
        format!("uuid:{}", self.mac)
    }
}

/// How the controller identifies itself in SSDP messages.
#[derive(Debug, Clone)]
struct Identity {
    /// Unique and stable, so monitors use it as the key for each controller.
    usn: String,
    /// For people: the host the controller runs on.
    hostname: String,
    /// `OS/version UPnP/1.1 product/version`, as UPnP specifies.
    server: String,
}

impl Identity {
    fn new(interface: &Interface) -> anyhow::Result<Self> {
        let hostname = nix::unistd::gethostname().context("could not get the hostname")?;
        let os = nix::sys::utsname::uname().context("could not get the OS version")?;
        Ok(Self {
            usn: interface.usn(),
            hostname: header_value(&hostname.to_string_lossy()),
            server: header_value(&format!(
                "{}/{} UPnP/1.1 decide-core/{}",
                os.sysname().to_string_lossy(),
                os.release().to_string_lossy(),
                version(),
            )),
        })
    }
}

/// The controller's version, with the commit it was built from as build metadata.
fn version() -> String {
    let sha = env!("VERGEN_GIT_SHA");
    let short = sha.get(..7).unwrap_or(sha);
    format!("{}+{}", env!("CARGO_PKG_VERSION"), short)
}

/// Removes characters that would break the message, such as line breaks.
fn header_value(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// Advertises the controller until stopped.
pub struct Advertiser {
    identity: Identity,
    stop: CancellationToken,
    responder: JoinHandle<()>,
    notifier: JoinHandle<UdpSocket>,
}

impl Advertiser {
    /// Opens the SSDP sockets on `interface` and starts announcing the controller
    /// and answering searches. Must be called from within a tokio runtime.
    pub fn start(interface: Interface) -> anyhow::Result<Self> {
        let identity = Identity::new(&interface)?;
        let search_sock =
            join_multicast(interface.addr).context("could not join the SSDP multicast group")?;
        let notify_sock = notify_socket(interface.addr)
            .context("could not open a socket for SSDP notifications")?;
        let stop = CancellationToken::new();
        let responder = tokio::spawn(answer_searches(
            search_sock,
            search_reply(&identity),
            stop.clone(),
        ));
        let notifier = tokio::spawn(notify_alive(
            notify_sock,
            alive_message(&identity),
            stop.clone(),
        ));
        info!(
            "advertising {} on {} ({}) as {}, server {}",
            identity.hostname, interface.addr, interface.mac, identity.usn, identity.server
        );
        Ok(Self {
            identity,
            stop,
            responder,
            notifier,
        })
    }

    /// Stops advertising and sends `ssdp:byebye`, so monitors know the controller
    /// stopped on purpose. Do not call this if the controller failed: dropping the
    /// advertiser instead lets the advertisement expire.
    pub async fn say_goodbye(mut self) {
        self.stop.cancel();
        let _ = (&mut self.responder).await;
        let Ok(sock) = (&mut self.notifier).await else {
            warn!("could not send ssdp:byebye: notifier task failed");
            return;
        };
        match sock
            .send_to(&byebye_message(&self.identity), SSDP_ADDR)
            .await
        {
            Ok(_) => info!("sent ssdp:byebye"),
            Err(error) => warn!("could not send ssdp:byebye: {}", error),
        }
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        // Without this, the tasks would keep advertising a controller that has
        // stopped running requests.
        self.stop.cancel();
    }
}

/// Answers `ssdp:discover` searches until `stop` is cancelled.
async fn answer_searches(sock: UdpSocket, reply: Vec<u8>, stop: CancellationToken) {
    let mut buf = [0; 2048];
    loop {
        let received = tokio::select! {
            _ = stop.cancelled() => return,
            received = sock.recv_from(&mut buf) => received,
        };
        let (len, src) = match received {
            Ok(received) => received,
            Err(error) => {
                warn!("could not receive on the SSDP socket: {}", error);
                continue;
            }
        };
        if !is_search(&buf[..len]) {
            continue;
        }
        debug!("ssdp:discover from {}", src);
        if let Err(error) = sock.send_to(&reply, src).await {
            warn!("could not answer ssdp:discover from {}: {}", src, error);
        }
    }
}

/// Sends `ssdp:alive` every NOTIFY_INTERVAL until `stop` is cancelled, then
/// returns the socket so it can be used to send `ssdp:byebye`.
async fn notify_alive(sock: UdpSocket, alive: Vec<u8>, stop: CancellationToken) -> UdpSocket {
    loop {
        match sock.send_to(&alive, SSDP_ADDR).await {
            Ok(_) => trace!("sent ssdp:alive"),
            Err(error) => warn!("could not send ssdp:alive: {}", error),
        }
        tokio::select! {
            _ = stop.cancelled() => return sock,
            _ = tokio::time::sleep(NOTIFY_INTERVAL) => {}
        }
    }
}

/// Opens a UDP socket bound to the SSDP port and joined to the multicast group on
/// the interface with address `interface_addr`.
fn join_multicast(interface_addr: Ipv4Addr) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Another SSDP service, or a monitor on the same host, may already use the port.
    socket.set_reuse_address(true)?;
    socket.join_multicast_v4(&SSDP_MCAST, &interface_addr)?;
    socket.set_multicast_ttl_v4(2)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, SSDP_PORT)).into())?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

/// Opens a UDP socket for sending notifications from `interface_addr`.
fn notify_socket(interface_addr: Ipv4Addr) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_multicast_ttl_v4(2)?;
    socket.bind(&SocketAddr::from((interface_addr, 0)).into())?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

/// Returns true if `data` is an `ssdp:discover` search for the controller's
/// service type or for all services.
fn is_search(data: &[u8]) -> bool {
    let mut headers = [httparse::EMPTY_HEADER; 16];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(request.parse(data), Ok(httparse::Status::Complete(_))) {
        return false;
    }
    if request.method != Some("M-SEARCH") || request.path != Some("*") {
        return false;
    }
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value)
    };
    let st = header("st");
    header("man") == Some(b"\"ssdp:discover\"")
        && (st == Some(SERVICE_TYPE.as_bytes()) || st == Some(b"ssdp:all"))
}

fn search_reply(identity: &Identity) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nST: {}\r\nUSN: {}\r\nCache-Control: max-age={}\r\nSERVER: {}\r\nHOSTNAME: {}\r\n\r\n",
        SERVICE_TYPE, identity.usn, MAX_AGE, identity.server, identity.hostname,
    )
    .into_bytes()
}

fn alive_message(identity: &Identity) -> Vec<u8> {
    format!(
        "NOTIFY * HTTP/1.1\r\nHost: {}\r\nCache-Control: max-age={}\r\nNT: {}\r\nNTS: ssdp:alive\r\nUSN: {}\r\nSERVER: {}\r\nHOSTNAME: {}\r\n\r\n",
        SSDP_ADDR,
        MAX_AGE,
        SERVICE_TYPE,
        identity.usn,
        identity.server,
        identity.hostname,
    )
    .into_bytes()
}

fn byebye_message(identity: &Identity) -> Vec<u8> {
    format!(
        "NOTIFY * HTTP/1.1\r\nHost: {}\r\nNT: {}\r\nNTS: ssdp:byebye\r\nUSN: {}\r\n\r\n",
        SSDP_ADDR, SERVICE_TYPE, identity.usn,
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(man: &str, st: &str) -> Vec<u8> {
        format!(
            "M-SEARCH * HTTP/1.1\r\nHost: 239.255.255.250:1900\r\nMAN: {}\r\nST: {}\r\nMX: 3\r\n\r\n",
            man, st
        )
        .into_bytes()
    }

    #[test]
    fn answers_searches_for_decide_or_all_services() {
        assert!(is_search(&search("\"ssdp:discover\"", "meliza.org:decide")));
        assert!(is_search(&search("\"ssdp:discover\"", "ssdp:all")));
    }

    #[test]
    fn ignores_other_messages() {
        assert!(!is_search(&search("\"ssdp:discover\"", "upnp:rootdevice")));
        assert!(!is_search(&search("ssdp:discover", "meliza.org:decide")));
        assert!(!is_search(
            b"M-SEARCH * HTTP/1.1\r\nST: meliza.org:decide\r\n\r\n"
        ));
        assert!(!is_search(
            b"NOTIFY * HTTP/1.1\r\nNT: meliza.org:decide\r\n\r\n"
        ));
        assert!(!is_search(b"M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\""));
        assert!(!is_search(b"not http"));
    }

    #[test]
    fn version_includes_the_commit() {
        let version = version();
        let (package, commit) = version.split_once('+').expect("version has build metadata");
        assert_eq!(package, env!("CARGO_PKG_VERSION"));
        assert!(env!("VERGEN_GIT_SHA").starts_with(commit));
    }

    #[test]
    fn header_values_cannot_break_the_message() {
        assert_eq!(
            header_value("bbb-01\r\nNTS: ssdp:byebye"),
            "bbb-01NTS: ssdp:byebye"
        );
    }

    #[test]
    fn max_age_allows_a_lost_notification() {
        assert!(Duration::from_secs(MAX_AGE) > NOTIFY_INTERVAL * 2);
    }

    fn header<'a>(headers: &'a [httparse::Header], name: &str) -> &'a [u8] {
        headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| panic!("missing header {}", name))
            .value
    }

    #[test]
    fn messages_identify_the_controller() {
        let identity = Identity {
            usn: "uuid:12:34:56:78:9a:bc".into(),
            hostname: "bbb-test".into(),
            server: "Linux/6.1.83 UPnP/1.1 decide-core/1.1.0+5c195bb".into(),
        };
        let usn = &identity.usn;

        let alive = alive_message(&identity);
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut request = httparse::Request::new(&mut headers);
        request.parse(&alive).unwrap();
        assert_eq!(request.method, Some("NOTIFY"));
        assert_eq!(header(request.headers, "nt"), SERVICE_TYPE.as_bytes());
        assert_eq!(header(request.headers, "nts"), b"ssdp:alive");
        assert_eq!(header(request.headers, "usn"), usn.as_bytes());
        assert_eq!(
            header(request.headers, "cache-control"),
            format!("max-age={}", MAX_AGE).as_bytes()
        );
        assert_eq!(header(request.headers, "hostname"), b"bbb-test");
        assert_eq!(
            header(request.headers, "server"),
            identity.server.as_bytes()
        );

        let byebye = byebye_message(&identity);
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut request = httparse::Request::new(&mut headers);
        request.parse(&byebye).unwrap();
        assert_eq!(header(request.headers, "nts"), b"ssdp:byebye");
        assert_eq!(header(request.headers, "usn"), usn.as_bytes());

        let reply = search_reply(&identity);
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut response = httparse::Response::new(&mut headers);
        response.parse(&reply).unwrap();
        assert_eq!(response.code, Some(200));
        assert_eq!(header(response.headers, "st"), SERVICE_TYPE.as_bytes());
        assert_eq!(header(response.headers, "usn"), usn.as_bytes());
        assert_eq!(header(response.headers, "hostname"), b"bbb-test");
        assert_eq!(
            header(response.headers, "server"),
            identity.server.as_bytes()
        );
    }
}
