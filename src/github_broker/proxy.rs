//! The per-run HTTPS proxy. git and gh in the container send it `CONNECT`
//! requests; it answers for github.com and api.github.com itself (with the
//! run CA), checks each request, adds the host's token and forwards it.

use super::{
    http::{self, BodyReader, Framing, Head},
    policy::{self, ApiRoute, GitRoute, PushParse, PushRules},
    tls,
};
use std::{
    io::{self, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_CONNECTIONS: usize = 32;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How much of a refused push the broker reads before answering anyway.
const MAX_REFUSED_PUSH_DRAIN: u64 = 4 * 1024 * 1024;
const MAX_API_BODY: usize = 8 * 1024 * 1024;
const MAX_GRAPHQL_BODY: usize = 1024 * 1024;
const MAX_PUSH_COMMANDS: usize = 1024 * 1024;
/// Hosts gh downloads from (release assets, archives, run logs). The broker
/// passes them through untouched: no token is added there.
const TUNNELED: [&str; 2] = ["codeload.github.com", "objects.githubusercontent.com"];
pub(crate) const PROXY_USER: &str = "pithos";

/// Where intercepted requests go. Tests point these at a local fake.
pub(crate) struct Upstream {
    pub(crate) git: String,
    pub(crate) api: String,
    pub(crate) tunnel: Option<SocketAddr>,
    pub(crate) https_only: bool,
}

impl Upstream {
    fn github() -> Self {
        Self {
            git: "https://github.com".into(),
            api: "https://api.github.com".into(),
            tunnel: None,
            https_only: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Git,
    Api,
}

struct Shared {
    /// The `Proxy-Authorization` credentials a client must send.
    proxy_credentials: String,
    secret: String,
    rules: PushRules,
    tls: Arc<rustls::ServerConfig>,
    agent: ureq::Agent,
    upstream: Upstream,
}

pub(crate) struct Broker {
    token: String,
    ca_pem: String,
    port: u16,
    stopped: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}

impl Broker {
    pub(crate) fn start(secret: String, rules: PushRules) -> io::Result<Self> {
        Self::start_with(secret, rules, Upstream::github())
    }

    pub(crate) fn start_with(
        secret: String,
        rules: PushRules,
        upstream: Upstream,
    ) -> io::Result<Self> {
        let authority = tls::authority()?;
        // Docker Desktop forwards host.docker.internal to the host's loopback.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|_| io::Error::other("broker token randomness unavailable"))?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .https_only(upstream.https_only)
                .proxy(None)
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .timeout_recv_response(Some(IDLE_TIMEOUT))
                .build(),
        );
        let shared = Arc::new(Shared {
            proxy_credentials: http::base64(format!("{PROXY_USER}:{token}").as_bytes()),
            secret,
            rules,
            tls: authority.server,
            agent,
            upstream,
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stopped);
        let acceptor = thread::Builder::new()
            .name("pithos-github".into())
            .spawn(move || serve(listener, shared, server_stop))?;
        Ok(Self {
            token,
            ca_pem: authority.ca_pem,
            port,
            stopped,
            acceptor: Some(acceptor),
        })
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

fn serve(listener: TcpListener, shared: Arc<Shared>, stopped: Arc<AtomicBool>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !stopped.load(Ordering::Acquire) {
        workers.retain(|worker| !worker.is_finished());
        if workers.len() >= MAX_CONNECTIONS {
            thread::sleep(POLL_INTERVAL);
            continue;
        }
        match listener.accept() {
            Ok((socket, _)) => {
                let shared = Arc::clone(&shared);
                if let Ok(worker) = thread::Builder::new()
                    .name("pithos-github-call".into())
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
    // Accepted sockets can inherit nonblocking mode on macOS.
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(HEAD_TIMEOUT))?;
    socket.set_write_timeout(Some(IDLE_TIMEOUT))?;
    let mut reader = BufReader::new(socket);
    let Some(head) = http::read_head(&mut reader)? else {
        return Ok(());
    };
    // A client must wait for our answer before it starts TLS.
    if !reader.buffer().is_empty() {
        return Ok(());
    }
    let mut socket = reader.into_inner();
    if head.method != "CONNECT" {
        return http::respond(
            &mut socket,
            405,
            &[],
            b"pithos github broker: use this as an HTTPS proxy\n",
        );
    }
    if !head
        .header("proxy-authorization")
        .is_some_and(|value| authorized(value, &shared.proxy_credentials))
    {
        return http::respond(
            &mut socket,
            407,
            &[("Proxy-Authenticate", "Basic realm=\"pithos-github\"")],
            b"pithos github broker: missing or wrong run token\n",
        );
    }
    let target = head.target.to_ascii_lowercase();
    let Some((host, "443")) = target.rsplit_once(':') else {
        return refuse_host(&mut socket);
    };
    match host {
        "github.com" => intercept(socket, Kind::Git, shared),
        "api.github.com" => intercept(socket, Kind::Api, shared),
        host if TUNNELED.contains(&host) => tunnel(socket, host, shared),
        _ => refuse_host(&mut socket),
    }
}

fn authorized(value: &[u8], expected: &str) -> bool {
    let Some(space) = value.iter().position(|b| *b == b' ') else {
        return false;
    };
    let (scheme, credentials) = value.split_at(space);
    scheme.eq_ignore_ascii_case(b"basic")
        && http::same_secret(expected.as_bytes(), credentials.trim_ascii())
}

fn refuse_host(socket: &mut TcpStream) -> io::Result<()> {
    http::respond(
        socket,
        403,
        &[],
        b"pithos github broker: only GitHub hosts go through this proxy\n",
    )
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

fn intercept(mut socket: TcpStream, kind: Kind, shared: &Shared) -> io::Result<()> {
    socket.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    let connection =
        rustls::ServerConnection::new(Arc::clone(&shared.tls)).map_err(io::Error::other)?;
    // The handshake and request head keep the short timeout.
    let mut tls = BufReader::new(rustls::StreamOwned::new(connection, socket));
    let Some(head) = http::read_head(&mut tls)? else {
        return Ok(());
    };
    tls.get_ref().sock.set_read_timeout(Some(IDLE_TIMEOUT))?;
    let result = serve_request(&mut tls, &head, kind, shared);
    let stream = tls.get_mut();
    stream.conn.send_close_notify();
    let _ = stream.flush();
    result
}

enum Outgoing<'a> {
    Empty,
    Bytes(Vec<u8>),
    Stream(&'a mut dyn Read),
}

fn serve_request(
    tls: &mut BufReader<Tls>,
    head: &Head,
    kind: Kind,
    shared: &Shared,
) -> io::Result<()> {
    let framing = match head.body_framing() {
        Ok(framing) => framing,
        Err(reason) => return deny(tls, kind, 400, reason),
    };
    match kind {
        Kind::Git => match policy::git_route(&head.method, &head.target) {
            Err(reason) => deny(tls, kind, 403, &reason),
            Ok(GitRoute::Advertise) => forward(tls, head, kind, shared, Outgoing::Empty),
            Ok(GitRoute::UploadPack) => {
                send_continue(tls, head)?;
                let response = {
                    let mut body = BodyReader::new(&mut *tls, framing);
                    send_upstream(head, kind, shared, Outgoing::Stream(&mut body))
                };
                relay(tls, response)
            }
            Ok(GitRoute::ReceivePack) => receive_pack(tls, head, framing, shared),
        },
        Kind::Api => match policy::api_route(&head.method, &head.target) {
            Err(reason) => deny(tls, kind, 403, &reason),
            Ok(route) => {
                let limit = match route {
                    ApiRoute::Pass => MAX_API_BODY,
                    ApiRoute::Graphql => MAX_GRAPHQL_BODY,
                };
                if route == ApiRoute::Graphql {
                    if let Some(encoding) = encoded(head) {
                        return deny(tls, kind, 415, &encoding);
                    }
                    let json = head.header("content-type").is_some_and(|value| {
                        value.split(|b| *b == b';').next().is_some_and(|media| {
                            media.trim_ascii().eq_ignore_ascii_case(b"application/json")
                        })
                    });
                    if !json {
                        return deny(tls, kind, 415, "GraphQL requests must be application/json");
                    }
                }
                let body = match buffered(tls, head, framing, limit)? {
                    Ok(body) => body,
                    Err((status, reason)) => return deny(tls, kind, status, reason),
                };
                if route == ApiRoute::Graphql {
                    if let Err(reason) = policy::graphql_allows(&body) {
                        return deny(tls, kind, 403, &reason);
                    }
                }
                let body = if body.is_empty() && framing == Framing::Length(0) {
                    Outgoing::Empty
                } else {
                    Outgoing::Bytes(body)
                };
                forward(tls, head, kind, shared, body)
            }
        },
    }
}

/// Why a body the broker must read is not plain bytes, if it isn't.
fn encoded(head: &Head) -> Option<String> {
    match head.header("content-encoding") {
        None if !head.has_header("content-encoding") => None,
        Some(value) if value.eq_ignore_ascii_case(b"identity") => None,
        _ => Some("cannot check a compressed request body".into()),
    }
}

fn send_continue(tls: &mut BufReader<Tls>, head: &Head) -> io::Result<()> {
    if head.expects_continue() {
        let stream = tls.get_mut();
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    Ok(())
}

/// The whole request body, or the status and reason to refuse it with.
fn buffered(
    tls: &mut BufReader<Tls>,
    head: &Head,
    framing: Framing,
    limit: usize,
) -> io::Result<Result<Vec<u8>, (u16, &'static str)>> {
    const TOO_LARGE: (u16, &str) = (413, "request body too large");
    if framing == Framing::Length(0) {
        return Ok(Ok(Vec::new()));
    }
    if matches!(framing, Framing::Length(length) if length > limit as u64) {
        return Ok(Err(TOO_LARGE));
    }
    send_continue(tls, head)?;
    match http::read_body(&mut BodyReader::new(&mut *tls, framing), limit) {
        Ok(body) => Ok(Ok(body)),
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => Ok(Err(TOO_LARGE)),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            Ok(Err((400, "malformed request body")))
        }
        Err(error) => Err(error),
    }
}

fn receive_pack(
    tls: &mut BufReader<Tls>,
    head: &Head,
    framing: Framing,
    shared: &Shared,
) -> io::Result<()> {
    if let Some(reason) = encoded(head) {
        return deny(tls, Kind::Git, 415, &reason);
    }
    send_continue(tls, head)?;
    // One reader for the whole body: it holds the framing state.
    let mut body = BodyReader::new(&mut *tls, framing);
    let mut prefix = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    let (commands, capabilities) = loop {
        match policy::parse_push_commands(&prefix) {
            PushParse::Done {
                commands,
                capabilities,
                ..
            } => break (commands, capabilities),
            PushParse::Invalid(reason) => return deny(body.get_mut(), Kind::Git, 403, reason),
            PushParse::NeedMore if prefix.len() > MAX_PUSH_COMMANDS => {
                return deny(body.get_mut(), Kind::Git, 413, "too many push commands");
            }
            PushParse::NeedMore => {}
        }
        let read = body.read(&mut chunk)?;
        if read == 0 {
            return deny(
                body.get_mut(),
                Kind::Git,
                400,
                "push ended before its commands",
            );
        }
        prefix.extend_from_slice(&chunk[..read]);
    };
    let verdicts = policy::check_push(&shared.rules, &commands);
    if verdicts.iter().any(Option::is_some) {
        // Read the rest so git sees our answer, not a broken pipe.
        // Bounded: a huge refused push gets its answer, then a closed socket.
        io::copy(
            &mut (&mut body).take(MAX_REFUSED_PUSH_DRAIN),
            &mut io::sink(),
        )?;
        return match policy::push_rejection(&capabilities, &commands, &verdicts) {
            Some(report) => http::respond(
                body.get_mut().get_mut(),
                200,
                &[
                    ("Content-Type", "application/x-git-receive-pack-result"),
                    ("Cache-Control", "no-cache"),
                ],
                &report,
            ),
            None => {
                let reasons: Vec<String> = verdicts.into_iter().flatten().collect();
                deny(body.get_mut(), Kind::Git, 403, &reasons.join("; "))
            }
        };
    }
    let response = {
        let mut stream = io::Cursor::new(prefix).chain(&mut body);
        send_upstream(head, Kind::Git, shared, Outgoing::Stream(&mut stream))
    };
    relay(body.get_mut(), response)
}

fn forward(
    tls: &mut BufReader<Tls>,
    head: &Head,
    kind: Kind,
    shared: &Shared,
    body: Outgoing<'_>,
) -> io::Result<()> {
    let response = send_upstream(head, kind, shared, body);
    relay(tls, response)
}

/// Headers the broker never passes upstream: it sets them itself, or they
/// belong to this hop, or GitHub has no use for them from a run.
fn dropped_request_header(name: &str) -> bool {
    http::hop_by_hop(name)
        || [
            "host",
            "authorization",
            "content-length",
            "expect",
            "cookie",
        ]
        .iter()
        .any(|drop| name.eq_ignore_ascii_case(drop))
}

fn send_upstream(
    head: &Head,
    kind: Kind,
    shared: &Shared,
    body: Outgoing<'_>,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let base = match kind {
        Kind::Git => &shared.upstream.git,
        Kind::Api => &shared.upstream.api,
    };
    // Policy already demands an origin-form target; check the result too,
    // since the token goes to whatever host this URI names.
    let uri: ureq::http::Uri = format!("{base}{}", head.target)
        .parse()
        .map_err(|_| "malformed request target".to_string())?;
    let expected: ureq::http::Uri = base.parse().map_err(|_| "bad upstream".to_string())?;
    if !policy::origin_form(&head.target)
        || uri.scheme() != expected.scheme()
        || uri.authority() != expected.authority()
    {
        return Err("malformed request target".into());
    }
    let mut request = ureq::http::Request::builder()
        .method(head.method.as_str())
        .uri(uri);
    for (name, value) in &head.headers {
        if !dropped_request_header(name) {
            request = request.header(name.as_str(), value.as_slice());
        }
    }
    let authorization = match kind {
        Kind::Git => format!(
            "Basic {}",
            http::base64(format!("x-access-token:{}", shared.secret).as_bytes())
        ),
        Kind::Api => format!("Bearer {}", shared.secret),
    };
    request = request.header("authorization", authorization);
    let invalid = |_| "could not pass this request on".to_string();
    let result = match body {
        Outgoing::Empty => shared.agent.run(request.body(()).map_err(invalid)?),
        Outgoing::Bytes(bytes) => shared.agent.run(request.body(bytes).map_err(invalid)?),
        Outgoing::Stream(reader) => shared.agent.run(
            request
                .body(ureq::SendBody::from_reader(reader))
                .map_err(invalid)?,
        ),
    };
    // ureq errors name the URL at most; the token is only ever in a header.
    result.map_err(|error| format!("GitHub request failed: {error}"))
}

fn relay(
    tls: &mut BufReader<Tls>,
    response: Result<ureq::http::Response<ureq::Body>, String>,
) -> io::Result<()> {
    let response = match response {
        Ok(response) => response,
        Err(reason) => {
            return http::respond(
                tls.get_mut(),
                502,
                &[],
                format!("pithos github broker: {reason}\n").as_bytes(),
            );
        }
    };
    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let mut head = format!("HTTP/1.1 {status} {}\r\n", http::reason(status)).into_bytes();
    for (name, value) in &parts.headers {
        if !http::hop_by_hop(name.as_str()) {
            head.extend_from_slice(name.as_str().as_bytes());
            head.extend_from_slice(b": ");
            head.extend_from_slice(value.as_bytes());
            head.extend_from_slice(b"\r\n");
        }
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    let stream = tls.get_mut();
    stream.write_all(&head)?;
    io::copy(&mut body.into_reader(), stream)?;
    stream.flush()
}

fn deny(tls: &mut BufReader<Tls>, kind: Kind, status: u16, reason: &str) -> io::Result<()> {
    let message = format!("pithos github broker: {reason}");
    match kind {
        Kind::Git => http::respond(
            tls.get_mut(),
            status,
            &[("Content-Type", "text/plain; charset=utf-8")],
            format!("{message}\n").as_bytes(),
        ),
        Kind::Api => {
            let body =
                serde_json::json!({ "message": message, "errors": [{ "message": message }] });
            http::respond(
                tls.get_mut(),
                status,
                &[("Content-Type", "application/json; charset=utf-8")],
                body.to_string().as_bytes(),
            )
        }
    }
}

fn tunnel(mut client: TcpStream, host: &str, shared: &Shared) -> io::Result<()> {
    let addresses: Vec<SocketAddr> = match shared.upstream.tunnel {
        Some(address) => vec![address],
        None => (host, 443).to_socket_addrs()?.collect(),
    };
    let Some(upstream) = addresses
        .iter()
        .find_map(|address| TcpStream::connect_timeout(address, CONNECT_TIMEOUT).ok())
    else {
        return http::respond(
            &mut client,
            502,
            &[],
            b"pithos github broker: host unreachable\n",
        );
    };
    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    for socket in [&client, &upstream] {
        socket.set_read_timeout(Some(IDLE_TIMEOUT))?;
        socket.set_write_timeout(Some(IDLE_TIMEOUT))?;
    }
    let (mut client_read, mut upstream_write) = (client.try_clone()?, upstream.try_clone()?);
    let outbound = thread::Builder::new()
        .name("pithos-github-tunnel".into())
        .spawn(move || {
            let _ = io::copy(&mut client_read, &mut upstream_write);
            let _ = upstream_write.shutdown(std::net::Shutdown::Write);
        })?;
    let mut upstream_read = upstream;
    let _ = io::copy(&mut upstream_read, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
    let _ = outbound.join();
    Ok(())
}

#[cfg(test)]
mod tests;
