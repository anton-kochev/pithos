//! The host Chrome's only way out. Chrome sends every connection here over
//! SOCKS5 with the host name unresolved. Run hosts (dotless and loopback
//! names) are tunnelled through the run's gateway, which decides what they
//! reach. Any other name is resolved here and connected only to addresses
//! that are not this Mac's own, so a public name that resolves to 127.0.0.1
//! (or to the Mac's LAN address) can't reach the Mac's local services.
use std::{
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const POLL: Duration = Duration::from_millis(50);
const HANDSHAKE: Duration = Duration::from_secs(10);
const CONNECT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 512;
const MAX_HEAD: usize = 4096;

/// SOCKS5 reply codes (RFC 1928).
mod reply {
    pub const OK: u8 = 0;
    pub const FAILURE: u8 = 1;
    pub const NOT_ALLOWED: u8 = 2;
    pub const NETWORK_UNREACHABLE: u8 = 3;
    pub const HOST_UNREACHABLE: u8 = 4;
    pub const REFUSED: u8 = 5;
    pub const COMMAND: u8 = 7;
    pub const ADDRESS_TYPE: u8 = 8;
}

/// Resolves a name to the addresses Pithos may connect to; tests replace it.
pub type Resolve = fn(&str, u16) -> io::Result<Vec<SocketAddr>>;

fn system_resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((name, port).to_socket_addrs()?.collect())
}

pub struct Egress {
    port: u16,
    stopped: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}

impl Egress {
    /// Listen on an ephemeral IPv4 loopback port for this run's Chrome.
    /// `gateway_port` is the run gateway's loopback port.
    pub fn start(gateway_port: u16) -> io::Result<Self> {
        Self::start_with(gateway_port, system_resolve)
    }

    fn start_with(gateway_port: u16, resolve: Resolve) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stopped = Arc::new(AtomicBool::new(false));
        let acceptor = {
            let stopped = Arc::clone(&stopped);
            thread::Builder::new()
                .name("pithos-host-browser-egress".into())
                .spawn(move || accept(listener, &stopped, gateway_port, resolve))?
        };
        Ok(Self {
            port,
            stopped,
            acceptor: Some(acceptor),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Egress {
    /// Stops new connections. Open tunnels end when Chrome, closed first,
    /// drops its side.
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

fn accept(listener: TcpListener, stopped: &AtomicBool, gateway_port: u16, resolve: Resolve) {
    let active = Arc::new(AtomicUsize::new(0));
    while !stopped.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if active.load(Ordering::Acquire) >= MAX_CONNECTIONS {
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                let active = Arc::clone(&active);
                let spawned = thread::Builder::new()
                    .name("pithos-host-browser-egress-conn".into())
                    .spawn(move || {
                        let _ = serve(stream, gateway_port, resolve);
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
                if spawned.is_err() {
                    // The closure, and with it the stream, is dropped.
                }
            }
            Err(_) => thread::sleep(POLL),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    Name(String),
    Ip(IpAddr),
}

impl Host {
    fn parse(name: &str) -> Self {
        let bare = name.trim_start_matches('[').trim_end_matches(']');
        match bare.parse() {
            Ok(ip) => Host::Ip(ip),
            Err(_) => Host::Name(name.to_ascii_lowercase()),
        }
    }

    /// Hosts Chrome used to send to the gateway: the gateway maps
    /// `localhost` and `pithos-app` names into the run and refuses the rest.
    fn for_gateway(&self) -> bool {
        match self {
            Host::Ip(ip) => ip.to_canonical().is_loopback(),
            Host::Name(name) => {
                let name = name.strip_suffix('.').unwrap_or(name);
                !name.contains('.') || name == "localhost" || name.ends_with(".localhost")
            }
        }
    }

    fn authority(&self, port: u16) -> String {
        match self {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]:{port}"),
            Host::Ip(ip) => format!("{ip}:{port}"),
            Host::Name(name) => format!("{name}:{port}"),
        }
    }
}

fn serve(mut client: TcpStream, gateway_port: u16, resolve: Resolve) -> io::Result<()> {
    client.set_nonblocking(false)?;
    client.set_read_timeout(Some(HANDSHAKE))?;
    client.set_write_timeout(Some(HANDSHAKE))?;
    let (host, port) = match handshake(&mut client)? {
        Ok(target) => target,
        Err(code) => return answer(&mut client, code),
    };
    let upstream = if host.for_gateway() {
        through_gateway(gateway_port, &host, port)
    } else {
        direct(&host, port, resolve, &own_addresses())
    };
    let upstream = match upstream {
        Ok(upstream) => upstream,
        Err(code) => return answer(&mut client, code),
    };
    answer(&mut client, reply::OK)?;
    client.set_read_timeout(None)?;
    client.set_write_timeout(None)?;
    splice(client, upstream)
}

/// The SOCKS5 greeting and CONNECT request: the target, or the reply code
/// that refuses it.
fn handshake(client: &mut TcpStream) -> io::Result<Result<(Host, u16), u8>> {
    let mut head = [0; 2];
    client.read_exact(&mut head)?;
    if head[0] != 5 {
        return Err(io::Error::other("not SOCKS5"));
    }
    let mut methods = vec![0; usize::from(head[1])];
    client.read_exact(&mut methods)?;
    if !methods.contains(&0) {
        client.write_all(&[5, 0xff])?;
        return Err(io::Error::other("no acceptable SOCKS5 method"));
    }
    client.write_all(&[5, 0])?;
    let mut request = [0; 4];
    client.read_exact(&mut request)?;
    if request[0] != 5 {
        return Err(io::Error::other("not SOCKS5"));
    }
    let host = match request[3] {
        1 => {
            let mut octets = [0; 4];
            client.read_exact(&mut octets)?;
            Host::Ip(IpAddr::from(octets))
        }
        3 => {
            let mut len = [0; 1];
            client.read_exact(&mut len)?;
            let mut name = vec![0; usize::from(len[0])];
            client.read_exact(&mut name)?;
            match String::from_utf8(name) {
                Ok(name) if !name.is_empty() => Host::parse(&name),
                _ => return Ok(Err(reply::ADDRESS_TYPE)),
            }
        }
        4 => {
            let mut octets = [0; 16];
            client.read_exact(&mut octets)?;
            Host::Ip(IpAddr::from(octets))
        }
        _ => return Ok(Err(reply::ADDRESS_TYPE)),
    };
    let mut port = [0; 2];
    client.read_exact(&mut port)?;
    if request[1] != 1 {
        return Ok(Err(reply::COMMAND));
    }
    Ok(Ok((host, u16::from_be_bytes(port))))
}

fn answer(client: &mut TcpStream, code: u8) -> io::Result<()> {
    client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0])
}

/// A CONNECT tunnel through the run gateway, which routes or refuses `host`.
fn through_gateway(gateway_port: u16, host: &Host, port: u16) -> Result<TcpStream, u8> {
    let gateway = SocketAddr::from((Ipv4Addr::LOCALHOST, gateway_port));
    let mut stream = TcpStream::connect_timeout(&gateway, CONNECT).map_err(|_| reply::FAILURE)?;
    let fail = |_| reply::FAILURE;
    stream.set_read_timeout(Some(CONNECT)).map_err(fail)?;
    let authority = host.authority(port);
    stream
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .map_err(fail)?;
    // Byte by byte: anything after the head belongs to the tunnel.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err(reply::FAILURE);
        }
        let mut byte = [0; 1];
        stream.read_exact(&mut byte).map_err(fail)?;
        head.push(byte[0]);
    }
    stream.set_read_timeout(None).map_err(fail)?;
    match head.get(9..12) {
        Some(b"200") => Ok(stream),
        Some(b"403") => Err(reply::NOT_ALLOWED),
        Some(b"502") => Err(reply::REFUSED),
        _ => Err(reply::FAILURE),
    }
}

/// Connect to `host` on an address that is not this Mac's own.
fn direct(host: &Host, port: u16, resolve: Resolve, own: &[IpAddr]) -> Result<TcpStream, u8> {
    let candidates = match host {
        Host::Ip(ip) => vec![SocketAddr::new(*ip, port)],
        Host::Name(name) => resolve(name, port).map_err(|_| reply::HOST_UNREACHABLE)?,
    };
    let allowed: Vec<_> = candidates
        .into_iter()
        .filter(|address| outside(address.ip(), own))
        .collect();
    if allowed.is_empty() {
        return Err(reply::NOT_ALLOWED);
    }
    let mut code = reply::HOST_UNREACHABLE;
    for address in allowed {
        match TcpStream::connect_timeout(&address, CONNECT) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                code = match error.kind() {
                    io::ErrorKind::ConnectionRefused => reply::REFUSED,
                    io::ErrorKind::NetworkUnreachable => reply::NETWORK_UNREACHABLE,
                    _ => reply::HOST_UNREACHABLE,
                }
            }
        }
    }
    Err(code)
}

/// Whether `ip` is somewhere other than this Mac. `own` is the Mac's
/// interface addresses, read per connection so a network change is seen.
fn outside(ip: IpAddr, own: &[IpAddr]) -> bool {
    let ip = ip.to_canonical();
    let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || broadcast
        || own.iter().any(|own| own.to_canonical() == ip))
}

fn own_addresses() -> Vec<IpAddr> {
    crate::docker::host_guard::host_addresses().unwrap_or_default()
}

/// Copy both ways until each side closes.
fn splice(client: TcpStream, upstream: TcpStream) -> io::Result<()> {
    let (mut client_read, mut upstream_write) = (client.try_clone()?, upstream.try_clone()?);
    let outbound = thread::Builder::new()
        .name("pithos-host-browser-egress-out".into())
        .spawn(move || {
            let _ = io::copy(&mut client_read, &mut upstream_write);
            let _ = upstream_write.shutdown(Shutdown::Write);
        })?;
    let (mut upstream_read, mut client_write) = (upstream, client);
    let _ = io::copy(&mut upstream_read, &mut client_write);
    let _ = client_write.shutdown(Shutdown::Write);
    let _ = outbound.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn run_hosts_go_to_the_gateway_and_dotted_names_do_not() {
        for host in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "pithos-app",
            "foo.localhost",
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(Host::parse(host).for_gateway(), "{host}");
        }
        for host in [
            "example.com",
            "localtest.me",
            "0.0.0.0",
            "192.168.1.245",
            "2001:db8::1",
        ] {
            assert!(!Host::parse(host).for_gateway(), "{host}");
        }
    }

    #[test]
    fn the_macs_own_addresses_are_never_outside() {
        let own = [
            IpAddr::from([192, 168, 1, 245]),
            IpAddr::from(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 7)),
        ];
        for ip in [
            "127.0.0.1",
            "127.9.9.9",
            "::1",
            "0.0.0.0",
            "::",
            "::ffff:127.0.0.1",
            "192.168.1.245",
            "::ffff:192.168.1.245",
            "fe80::7",
            "255.255.255.255",
            "224.0.0.1",
        ] {
            assert!(!outside(ip.parse().unwrap(), &own), "{ip}");
        }
        for ip in ["93.184.215.14", "192.168.1.10", "2606:4700::6810:84e5"] {
            assert!(outside(ip.parse().unwrap(), &own), "{ip}");
        }
    }

    fn connect(egress: &Egress, name: &str, port: u16) -> (TcpStream, u8) {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, egress.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(&[5, 1, 0]).unwrap();
        let mut choice = [0; 2];
        stream.read_exact(&mut choice).unwrap();
        assert_eq!(choice, [5, 0]);
        let mut request = vec![5, 1, 0, 3, name.len() as u8];
        request.extend_from_slice(name.as_bytes());
        request.extend_from_slice(&port.to_be_bytes());
        stream.write_all(&request).unwrap();
        let mut reply = [0; 10];
        stream.read_exact(&mut reply).unwrap();
        (stream, reply[1])
    }

    /// A one-shot gateway: answers CONNECT with `status`, then echoes.
    fn gateway(status: &'static str) -> (u16, JoinHandle<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0; 1];
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            stream
                .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
                .unwrap();
            let mut buffer = [0; 5];
            if status.starts_with("200") {
                stream.read_exact(&mut buffer).unwrap();
                stream.write_all(&buffer).unwrap();
            }
            String::from_utf8(head).unwrap()
        });
        (port, handle)
    }

    fn resolve_to_loopback(_: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
        ])
    }

    #[test]
    fn run_hosts_are_tunnelled_through_the_gateway() {
        let (gateway_port, gateway) = gateway("200 Connection Established");
        let egress = Egress::start(gateway_port).unwrap();
        let (mut stream, code) = connect(&egress, "localhost", 5173);
        assert_eq!(code, reply::OK);
        stream.write_all(b"hello").unwrap();
        let mut echo = [0; 5];
        stream.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"hello");
        assert!(
            gateway
                .join()
                .unwrap()
                .starts_with("CONNECT localhost:5173 HTTP/1.1\r\n")
        );
    }

    #[test]
    fn gateway_refusals_refuse_the_connection() {
        let (gateway_port, gateway) = gateway("403 Forbidden");
        let egress = Egress::start(gateway_port).unwrap();
        assert_eq!(connect(&egress, "127.0.0.1", 47811).1, reply::NOT_ALLOWED);
        assert!(
            gateway
                .join()
                .unwrap()
                .starts_with("CONNECT 127.0.0.1:47811 ")
        );
    }

    #[test]
    fn a_public_name_resolving_to_the_mac_is_refused() {
        let canary = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        canary.set_nonblocking(true).unwrap();
        let port = canary.local_addr().unwrap().port();
        let egress = Egress::start_with(1, resolve_to_loopback).unwrap();
        assert_eq!(connect(&egress, "localtest.me", port).1, reply::NOT_ALLOWED);
        assert_eq!(connect(&egress, "0.0.0.0", port).1, reply::NOT_ALLOWED);
        thread::sleep(Duration::from_millis(100));
        assert!(canary.accept().is_err(), "the Mac's service was reached");
    }

    #[test]
    fn the_macs_lan_address_is_refused() {
        let own = own_addresses();
        let Some(lan) = own
            .iter()
            .find(|ip| !ip.is_loopback() && ip.is_ipv4())
            .copied()
        else {
            return; // No external interface on this machine.
        };
        let canary = TcpListener::bind((lan, 0)).unwrap();
        canary.set_nonblocking(true).unwrap();
        let port = canary.local_addr().unwrap().port();
        let egress = Egress::start(1).unwrap();
        assert_eq!(
            connect(&egress, &lan.to_string(), port).1,
            reply::NOT_ALLOWED
        );
        thread::sleep(Duration::from_millis(100));
        assert!(canary.accept().is_err(), "the Mac's service was reached");
    }

    #[test]
    fn only_connect_is_supported() {
        let egress = Egress::start(1).unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, egress.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(&[5, 1, 0]).unwrap();
        let mut choice = [0; 2];
        stream.read_exact(&mut choice).unwrap();
        // UDP ASSOCIATE for example.com:53.
        let mut request = vec![5, 3, 0, 3, 11];
        request.extend_from_slice(b"example.com");
        request.extend_from_slice(&53u16.to_be_bytes());
        stream.write_all(&request).unwrap();
        let mut reply = [0; 10];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(reply[1], reply::COMMAND);
    }
}
