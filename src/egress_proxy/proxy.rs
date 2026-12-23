//! Standalone per-run HTTPS `CONNECT` allowlist proxy (used when the LLM
//! broker is not active). Performs no TLS interception: validates the run
//! token, checks [`EgressPolicy`], resolves on the host, refuses non-public
//! IPs, and blind-tunnels `:443`.

use super::policy::EgressPolicy;
use crate::https_broker::{
    connect::{self, ConnectRequest, POLL_INTERVAL, Slots, TunnelOutcome},
    http,
};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

const MAX_TUNNEL_CONNECTIONS: usize = 256;
const REALM: &str = "pithos-egress";
const ERROR_PREFIX: &str = "pithos egress";

struct Shared {
    proxy_credentials: String,
    policy: Arc<EgressPolicy>,
    slots: Arc<Slots>,
    tunnel_override: Option<SocketAddr>,
}

pub(crate) struct Proxy {
    token: String,
    port: u16,
    stopped: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}

impl Proxy {
    pub(crate) fn start(policy: Arc<EgressPolicy>) -> io::Result<Self> {
        Self::start_with(policy, None, MAX_TUNNEL_CONNECTIONS)
    }

    pub(crate) fn start_with(
        policy: Arc<EgressPolicy>,
        tunnel_override: Option<SocketAddr>,
        cap: usize,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let token = connect::random_token()?;
        let shared = Arc::new(Shared {
            proxy_credentials: connect::proxy_credentials(&token),
            policy,
            slots: Slots::new(cap),
            tunnel_override,
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stopped);
        let acceptor = thread::Builder::new()
            .name("pithos-egress".into())
            .spawn(move || serve(listener, shared, server_stop, cap))?;
        Ok(Self {
            token,
            port,
            stopped,
            acceptor: Some(acceptor),
        })
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

fn serve(listener: TcpListener, shared: Arc<Shared>, stopped: Arc<AtomicBool>, max_workers: usize) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !stopped.load(Ordering::Acquire) {
        workers.retain(|worker| !worker.is_finished());
        if workers.len() >= max_workers {
            thread::sleep(POLL_INTERVAL);
            continue;
        }
        match listener.accept() {
            Ok((socket, _)) => {
                let shared = Arc::clone(&shared);
                if let Ok(worker) = thread::Builder::new()
                    .name("pithos-egress-call".into())
                    .spawn(move || {
                        let _ = handle(socket, &shared);
                    })
                {
                    workers.push(worker);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }
}

fn handle(socket: TcpStream, shared: &Shared) -> io::Result<()> {
    let ConnectRequest::Ready { mut socket, target } =
        connect::read_connect(socket, &shared.proxy_credentials, REALM, ERROR_PREFIX)?
    else {
        return Ok(());
    };
    let host = match shared.policy.check_connect(&target) {
        Ok(host) => host,
        Err(message) => return http::respond(&mut socket, 403, &[], message.as_bytes()),
    };
    let Some(_permit) = shared.slots.try_acquire() else {
        return http::respond(
            &mut socket,
            503,
            &[],
            b"pithos egress: too many concurrent HTTPS tunnels\n",
        );
    };
    if connect::tunnel(
        socket,
        &host,
        shared.tunnel_override,
        true,
        ERROR_PREFIX,
        "pithos-egress-tunnel",
    )? == TunnelOutcome::NonPublicRefused
    {
        shared.policy.record_denial(&host, "non-public IP");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DomainPattern;
    use std::io::{Read, Write};
    use std::time::Duration;

    fn send(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        reply
    }

    #[test]
    fn proxy_enforces_auth_method_allowlist_and_tunnels_allowed_hosts() {
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let echo = thread::spawn(move || {
            let (mut s, _) = upstream.accept().unwrap();
            let mut buf = [0_u8; 4];
            s.read_exact(&mut buf).unwrap();
            s.write_all(&buf).unwrap();
        });

        let policy = Arc::new(EgressPolicy::new(
            vec![DomainPattern::parse("allowed.example").unwrap()],
            false,
            None,
        ));
        let proxy = Proxy::start_with(Arc::clone(&policy), Some(upstream_addr), 8).unwrap();
        let auth = connect::proxy_credentials(proxy.token());

        // Plain HTTP is refused with 405.
        let r405 = send(
            proxy.port(),
            "GET http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
        );
        assert!(r405.starts_with("HTTP/1.1 405 "), "{r405}");

        // Missing or wrong token returns 407 with Basic challenge.
        let r407 = send(
            proxy.port(),
            "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\n\r\n",
        );
        assert!(r407.starts_with("HTTP/1.1 407 "), "{r407}");
        assert!(
            r407.contains("Proxy-Authenticate: Basic realm=\"pithos-egress\""),
            "{r407}"
        );

        // Denied host returns 403 and records in policy summary.
        let r403 = send(
            proxy.port(),
            &format!(
                "CONNECT denied.example:443 HTTP/1.1\r\nHost: denied.example:443\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
            ),
        );
        assert!(r403.starts_with("HTTP/1.1 403 "), "{r403}");
        assert!(r403.contains("denied.example"), "{r403}");
        assert!(
            policy
                .summary_lines()
                .iter()
                .any(|l| l.contains("denied.example (1x)"))
        );

        // Allowed host tunnels bidirectionally.
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "CONNECT allowed.example:443 HTTP/1.1\r\nHost: allowed.example:443\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
        )
        .unwrap();
        let mut head = [0_u8; 39];
        stream.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        stream.write_all(b"ping").unwrap();
        let mut pong = [0_u8; 4];
        stream.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"ping");
        echo.join().unwrap();
    }

    #[test]
    fn proxy_refuses_allowed_host_resolving_to_non_public_ip_and_records_denial() {
        // Bypass DomainPattern::parse so `localhost` passes the allowlist check
        // and reaches tunnel DNS resolution deterministically on every host.
        let policy = Arc::new(EgressPolicy::new(
            vec![DomainPattern::Exact("localhost".into())],
            false,
            None,
        ));
        let proxy = Proxy::start_with(Arc::clone(&policy), None, 4).unwrap();
        let auth = connect::proxy_credentials(proxy.token());
        let reply = send(
            proxy.port(),
            &format!(
                "CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
            ),
        );
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        assert!(
            policy
                .summary_lines()
                .iter()
                .any(|l| l.contains("localhost (1x)")),
            "{:?}",
            policy.summary_lines()
        );
    }
}
