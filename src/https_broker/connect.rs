//! Shared `CONNECT` proxy primitives: run-token authentication, connection
//! slot caps, TLS upgrade, and blind TCP tunneling with optional public-IP
//! validation.

use super::http::{self, Head};
use std::{
    io::{self, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const PROXY_USER: &str = "pithos";
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(10);
pub(crate) const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// After an answer, how long to wait for more request bytes before closing,
/// and the most time to spend discarding them.
const LINGER_IDLE: Duration = Duration::from_secs(2);
const LINGER_TOTAL: Duration = Duration::from_secs(30);

pub(crate) type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// A bounded pool of concurrent connection slots. Dropping a [`Permit`] frees
/// its slot immediately.
pub(crate) struct Slots {
    in_use: AtomicUsize,
    limit: usize,
}

pub(crate) struct Permit {
    slots: Arc<Slots>,
}

impl Slots {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            in_use: AtomicUsize::new(0),
            limit,
        })
    }

    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<Permit> {
        let mut current = self.in_use.load(Ordering::Acquire);
        loop {
            if current >= self.limit {
                return None;
            }
            match self.in_use.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Permit {
                        slots: Arc::clone(self),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.slots.in_use.fetch_sub(1, Ordering::Release);
    }
}

/// 32 random bytes, hex-encoded, for per-run `Proxy-Authorization`.
pub(crate) fn random_token() -> io::Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| io::Error::other("broker token randomness unavailable"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn proxy_credentials(token: &str) -> String {
    http::base64(format!("{PROXY_USER}:{token}").as_bytes())
}

pub(crate) fn authorized(value: &[u8], expected: &str) -> bool {
    let Some(space) = value.iter().position(|b| *b == b' ') else {
        return false;
    };
    let (scheme, credentials) = value.split_at(space);
    scheme.eq_ignore_ascii_case(b"basic")
        && http::same_secret(expected.as_bytes(), credentials.trim_ascii())
}

/// Outcome of reading and authenticating a `CONNECT` head on a fresh socket.
pub(crate) enum ConnectRequest {
    /// Client closed cleanly before sending a request, or sent early bytes, or
    /// was already answered with 405/407.
    Handled,
    /// Authenticated `CONNECT` targeting `target` (lowercased `host:port`).
    Ready { socket: TcpStream, target: String },
}

/// Configure timeouts, read the `CONNECT` head, and verify `Proxy-Authorization`.
pub(crate) fn read_connect(
    socket: TcpStream,
    expected_credentials: &str,
    realm: &str,
    error_prefix: &str,
) -> io::Result<ConnectRequest> {
    // Accepted sockets can inherit nonblocking mode on macOS.
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(HEAD_TIMEOUT))?;
    socket.set_write_timeout(Some(IDLE_TIMEOUT))?;
    let mut reader = BufReader::new(socket);
    let Some(head) = http::read_connect_head(&mut reader)? else {
        return Ok(ConnectRequest::Handled);
    };
    // A client must wait for our answer before it starts TLS.
    if !reader.buffer().is_empty() {
        return Ok(ConnectRequest::Handled);
    }
    let mut socket = reader.into_inner();
    if head.method != "CONNECT" {
        http::respond(
            &mut socket,
            405,
            &[],
            format!("{error_prefix}: use this as an HTTPS proxy\n").as_bytes(),
        )?;
        return Ok(ConnectRequest::Handled);
    }
    if !head
        .header("proxy-authorization")
        .is_some_and(|value| authorized(value, expected_credentials))
    {
        let challenge = format!("Basic realm=\"{realm}\"");
        http::respond(
            &mut socket,
            407,
            &[("Proxy-Authenticate", challenge.as_str())],
            format!("{error_prefix}: missing or wrong run token\n").as_bytes(),
        )?;
        return Ok(ConnectRequest::Handled);
    }
    Ok(ConnectRequest::Ready {
        socket,
        target: head.target.to_ascii_lowercase(),
    })
}

/// Send `200 Connection Established`, perform the TLS handshake with `server`,
/// read one HTTP/1.1 request head under `HEAD_TIMEOUT`, then switch the socket
/// to `IDLE_TIMEOUT` and run `serve`. Closes with [`linger`], so an answer
/// sent before the request body was read still arrives whole.
pub(crate) fn intercept_one<F>(
    mut socket: TcpStream,
    server: Arc<rustls::ServerConfig>,
    serve: F,
) -> io::Result<()>
where
    F: FnOnce(&mut BufReader<Tls>, &Head) -> io::Result<()>,
{
    socket.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    let connection = rustls::ServerConnection::new(server).map_err(io::Error::other)?;
    // The handshake and request head keep the short timeout.
    let mut tls = BufReader::new(rustls::StreamOwned::new(connection, socket));
    let Some(head) = http::read_head(&mut tls)? else {
        return Ok(());
    };
    tls.get_ref().sock.set_read_timeout(Some(IDLE_TIMEOUT))?;
    let result = serve(&mut tls, &head);
    let stream = tls.get_mut();
    stream.conn.send_close_notify();
    let _ = stream.flush();
    linger(&mut stream.sock);
    result
}

/// End our side, then discard what the client still sends until it closes.
/// Closing with request bytes unread resets the connection, and a reset can
/// destroy an answer the client has not read yet. The bytes are discarded
/// undecrypted.
fn linger(socket: &mut TcpStream) {
    let deadline = Instant::now() + LINGER_TOTAL;
    if socket.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let mut discard = [0_u8; 16 * 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero()
            || socket
                .set_read_timeout(Some(left.min(LINGER_IDLE)))
                .is_err()
        {
            return;
        }
        match socket.read(&mut discard) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

pub(crate) fn send_continue(tls: &mut BufReader<Tls>, head: &Head) -> io::Result<()> {
    if head.expects_continue() {
        let stream = tls.get_mut();
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    Ok(())
}

/// True only for globally routable public IPs. Rejects loopback, RFC 1918,
/// link-local / cloud metadata (`169.254/16`), CGNAT (`100.64/10`), IPv6 ULA,
/// IPv4-mapped non-public addresses, multicast, and reserved ranges so a host
/// blind tunnel cannot bypass `host_guard`.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    let private_or_special = a == 0 // 0.0.0.0/8 ("this" network / unspecified)
        || a == 10 // 10.0.0.0/8 (RFC 1918)
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 (CGNAT, RFC 6598)
        || a == 127 // 127.0.0.0/8 (loopback)
        || (a == 169 && b == 254) // 169.254.0.0/16 (link-local / metadata)
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 (RFC 1918)
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 (IETF protocol)
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 (TEST-NET-1)
        || (a == 192 && b == 168) // 192.168.0.0/16 (RFC 1918)
        || (a == 198 && (18..=19).contains(&b)) // 198.18.0.0/15 (benchmarking)
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 (TEST-NET-2)
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 (TEST-NET-3)
        || a >= 224; // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved / broadcast
    !private_or_special
}

fn is_public_v6(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_public_v4(mapped);
    }
    if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
        return false;
    }
    let seg = v6.segments();
    // IPv4-compatible legacy ::a.b.c.d
    if seg[..6] == [0, 0, 0, 0, 0, 0] {
        return false;
    }
    // NAT64 well-known (64:ff9b::/96) and local-use (64:ff9b:1::/48)
    if seg[0] == 0x0064 && seg[1] == 0xff9b {
        return false;
    }
    // Discard-only 100::/64
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return false;
    }
    // Documentation 2001:db8::/32
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    // Unique local fc00::/7
    if seg[0] & 0xfe00 == 0xfc00 {
        return false;
    }
    // Link-local fe80::/10 and deprecated site-local fec0::/10
    if seg[0] & 0xffc0 == 0xfe80 || seg[0] & 0xffc0 == 0xfec0 {
        return false;
    }
    true
}

/// Outcome of [`tunnel`]. Callers that enforce an egress policy can record
/// [`TunnelOutcome::NonPublicRefused`] in their denial log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TunnelOutcome {
    Tunneled,
    NonPublicRefused,
    Unreachable,
}

/// Blind TCP tunnel for `:443`. When `public_ip_only` is true (and no test
/// `override_addr` is supplied), every resolved address must pass
/// [`is_public_ip`] before connecting.
pub(crate) fn tunnel(
    mut client: TcpStream,
    host: &str,
    override_addr: Option<SocketAddr>,
    public_ip_only: bool,
    error_prefix: &str,
    thread_name: &str,
) -> io::Result<TunnelOutcome> {
    let addresses: Vec<SocketAddr> = match override_addr {
        Some(address) => vec![address],
        None => {
            // Strip optional IPv6 brackets (e.g. `[::1]` from `CONNECT [::1]:443`).
            let bare = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            let Ok(iter) = (bare, 443).to_socket_addrs() else {
                http::respond(
                    &mut client,
                    502,
                    &[],
                    format!("{error_prefix}: host unreachable\n").as_bytes(),
                )?;
                return Ok(TunnelOutcome::Unreachable);
            };
            let resolved: Vec<SocketAddr> = iter.collect();
            if public_ip_only
                && (resolved.is_empty() || resolved.iter().any(|addr| !is_public_ip(addr.ip())))
            {
                http::respond(
                    &mut client,
                    403,
                    &[],
                    format!("{error_prefix}: non-public destination refused\n").as_bytes(),
                )?;
                return Ok(TunnelOutcome::NonPublicRefused);
            }
            resolved
        }
    };
    let Some(upstream) = addresses
        .iter()
        .find_map(|address| TcpStream::connect_timeout(address, CONNECT_TIMEOUT).ok())
    else {
        http::respond(
            &mut client,
            502,
            &[],
            format!("{error_prefix}: host unreachable\n").as_bytes(),
        )?;
        return Ok(TunnelOutcome::Unreachable);
    };
    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    for socket in [&client, &upstream] {
        socket.set_read_timeout(Some(IDLE_TIMEOUT))?;
        socket.set_write_timeout(Some(IDLE_TIMEOUT))?;
    }
    let (mut client_read, mut upstream_write) = (client.try_clone()?, upstream.try_clone()?);
    let outbound = thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let _ = io::copy(&mut client_read, &mut upstream_write);
            let _ = upstream_write.shutdown(Shutdown::Write);
        })?;
    let mut upstream_read = upstream;
    let _ = io::copy(&mut upstream_read, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    let _ = outbound.join();
    Ok(TunnelOutcome::Tunneled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ip_filter_rejects_local_private_metadata_and_mapped_ranges() {
        for blocked in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:192.168.1.1",
            "64:ff9b::1.1.1.1",
            "100::1",
            "2001:db8::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "must reject {blocked}");
        }
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "must allow {allowed}");
        }
    }

    #[test]
    fn slots_enforce_cap_and_release_on_drop() {
        let slots = Slots::new(2);
        let p1 = slots.try_acquire().unwrap();
        let p2 = slots.try_acquire().unwrap();
        assert!(slots.try_acquire().is_none());
        drop(p1);
        let p3 = slots.try_acquire().unwrap();
        assert!(slots.try_acquire().is_none());
        drop((p2, p3));
        assert!(slots.try_acquire().is_some());
    }
}
