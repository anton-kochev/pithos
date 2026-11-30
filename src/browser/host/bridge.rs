//! The loopback WebSocket Pi's client reaches through `host.docker.internal`,
//! relayed to Chrome's CDP pipe. Only Pithos holds the pipe; this listener is
//! the one way in, and it admits one authenticated client at a time.
use super::relay::{Out, Relay};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    process::Child,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http,
    protocol::WebSocketConfig,
};

pub const PATH: &str = "/cdp";
/// Concurrent connections, the active client included.
const MAX_CONNECTIONS: usize = 4;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CLIENT_MESSAGE: usize = 16 << 20;
const MAX_CHROME_MESSAGE: usize = 256 << 20;
const START_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// A started Chrome and the parent ends of its CDP pipe (fds 3 and 4 in Chrome).
pub struct Process {
    pub child: Child,
    /// Commands to Chrome.
    pub input: File,
    /// Replies and events from Chrome.
    pub output: File,
}

/// Starts Chrome; a test seam for a fake browser on the same pipe protocol.
pub trait Launch: Send + Sync + 'static {
    fn launch(&self) -> io::Result<Process>;
}

struct Chrome {
    writer: Arc<Mutex<File>>,
    child: Child,
    epoch: u64,
}

#[derive(Default)]
struct Hub {
    relay: Relay,
    chrome: Option<Chrome>,
    client: Option<(u64, mpsc::Sender<String>)>,
    waiters: HashMap<u32, mpsc::Sender<Value>>,
    epoch: u64,
}

struct Shared {
    hub: Mutex<Hub>,
    launcher: Box<dyn Launch>,
    launching: Mutex<()>,
    stopped: AtomicBool,
}

pub struct Bridge {
    port: u16,
    token: Arc<str>,
    shared: Arc<Shared>,
    acceptor: Option<JoinHandle<()>>,
}

impl Bridge {
    /// Listen on an ephemeral IPv4 loopback port. Docker Desktop forwards
    /// `host.docker.internal` there; nothing listens on an external interface.
    pub fn start(launcher: Box<dyn Launch>, token: String) -> io::Result<Self> {
        if token.len() < 32 {
            return Err(io::Error::other("host browser token is too short"));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let token: Arc<str> = token.into();
        let shared = Arc::new(Shared {
            hub: Mutex::default(),
            launcher,
            launching: Mutex::new(()),
            stopped: AtomicBool::new(false),
        });
        let acceptor = {
            let (shared, token) = (Arc::clone(&shared), Arc::clone(&token));
            thread::Builder::new()
                .name("pithos-host-browser".into())
                .spawn(move || accept(listener, shared, token))?
        };
        Ok(Self {
            port,
            token,
            shared,
            acceptor: Some(acceptor),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Start Chrome now if it is not running, and wait until it is ready.
    pub fn ensure_chrome(&self) -> io::Result<()> {
        ensure_chrome(&self.shared)
    }

    #[cfg(test)]
    pub fn chrome_running(&self) -> bool {
        self.shared.hub.lock().unwrap().chrome.is_some()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
        let closing = {
            let mut hub = self.shared.hub.lock().unwrap();
            hub.client = None;
            hub.waiters.clear();
            let close = hub.relay.internal("Browser.close", json!({}));
            hub.chrome.take().map(|chrome| (chrome, close))
        };
        if let Some((chrome, close)) = closing {
            // Ask first so the profile shuts down cleanly, then insist.
            let _ = write_frame(&chrome.writer, &close);
            reap(chrome.child, CLOSE_GRACE);
        }
    }
}

fn write_frame(writer: &Mutex<File>, text: &str) -> io::Result<()> {
    let mut frame = Vec::with_capacity(text.len() + 1);
    frame.extend_from_slice(text.as_bytes());
    frame.push(0);
    writer.lock().unwrap().write_all(&frame)
}

/// Wait for Chrome to exit, then end its process group.
fn reap(mut child: Child, grace: Duration) {
    let wait = |child: &mut Child, limit: Duration| {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        false
    };
    if wait(&mut child, grace) {
        return;
    }
    let group = child.id() as libc::pid_t;
    // SAFETY: Chrome leads its own process group (set before exec) and is
    // still an unreaped child, so the group id cannot have been reused.
    unsafe { libc::kill(-group, libc::SIGTERM) };
    if wait(&mut child, Duration::from_secs(2)) {
        return;
    }
    // SAFETY: as above; the child is still unreaped.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    let _ = child.kill();
    let _ = child.wait();
}

fn ensure_chrome(shared: &Arc<Shared>) -> io::Result<()> {
    let _launching = shared.launching.lock().unwrap();
    if shared.hub.lock().unwrap().chrome.is_some() {
        return Ok(());
    }
    if shared.stopped.load(Ordering::Acquire) {
        return Err(io::Error::other("host browser is stopping"));
    }
    let Process {
        child,
        input,
        output,
    } = shared.launcher.launch()?;
    let epoch = {
        let mut hub = shared.hub.lock().unwrap();
        hub.epoch += 1;
        let epoch = hub.epoch;
        hub.relay.chrome_started();
        hub.waiters.clear();
        hub.chrome = Some(Chrome {
            writer: Arc::new(Mutex::new(input)),
            child,
            epoch,
        });
        epoch
    };
    let reader = Arc::clone(shared);
    thread::Builder::new()
        .name("pithos-chrome-pipe".into())
        .spawn(move || read_chrome(reader, output, epoch))?;
    let ready = call(shared, "Browser.getVersion", json!({}), START_TIMEOUT)
        .is_some_and(|reply| reply.get("result").is_some());
    // Downloads would land anywhere on the Mac; refuse them before Pi acts.
    let denied = ready
        && call(
            shared,
            "Browser.setDownloadBehavior",
            json!({"behavior": "deny"}),
            Duration::from_secs(5),
        )
        .is_some_and(|reply| reply.get("result").is_some());
    if denied {
        return Ok(());
    }
    let chrome = {
        let mut hub = shared.hub.lock().unwrap();
        if hub.chrome.as_ref().is_some_and(|c| c.epoch == epoch) {
            hub.chrome.take()
        } else {
            None
        }
    };
    if let Some(chrome) = chrome {
        reap(chrome.child, Duration::ZERO);
    }
    Err(io::Error::other(if ready {
        "host Chrome did not accept the Pithos download policy"
    } else {
        "host Chrome did not start; quit any Chrome still using the Pithos profile and retry"
    }))
}

/// Send a Pithos command and wait for Chrome's reply.
fn call(shared: &Shared, method: &str, params: Value, timeout: Duration) -> Option<Value> {
    let (tx, rx) = mpsc::channel();
    let (id, text, writer) = {
        let mut hub = shared.hub.lock().unwrap();
        let writer = hub.chrome.as_ref()?.writer.clone();
        let (id, text) = hub.relay.awaited(method, params);
        hub.waiters.insert(id, tx);
        (id, text, writer)
    };
    let reply = write_frame(&writer, &text)
        .ok()
        .and_then(|()| rx.recv_timeout(timeout).ok());
    shared.hub.lock().unwrap().waiters.remove(&id);
    reply
}

fn read_chrome(shared: Arc<Shared>, mut output: File, epoch: u64) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut scanned = 0;
    let mut chunk = vec![0; 64 * 1024];
    'pipe: loop {
        let read = match output.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        buffer.extend_from_slice(&chunk[..read]);
        loop {
            let Some(end) = buffer[scanned..].iter().position(|b| *b == 0) else {
                scanned = buffer.len();
                break;
            };
            let end = scanned + end;
            if let Ok(text) = std::str::from_utf8(&buffer[..end]) {
                deliver(&shared, epoch, text);
            }
            buffer.drain(..=end);
            scanned = 0;
        }
        if buffer.len() > MAX_CHROME_MESSAGE {
            break 'pipe;
        }
    }
    chrome_gone(&shared, epoch);
}

fn deliver(shared: &Shared, epoch: u64, text: &str) {
    let (writes, writer) = {
        let mut hub = shared.hub.lock().unwrap();
        let Some(writer) = hub
            .chrome
            .as_ref()
            .filter(|chrome| chrome.epoch == epoch)
            .map(|chrome| chrome.writer.clone())
        else {
            return;
        };
        let mut writes = Vec::new();
        for out in hub.relay.on_chrome(text) {
            match out {
                Out::Client(text) => {
                    if let Some((_, client)) = &hub.client {
                        let _ = client.send(text);
                    }
                }
                Out::Chrome(text) => writes.push(text),
                Out::Reply(id, value) => {
                    if let Some(waiter) = hub.waiters.remove(&id) {
                        let _ = waiter.send(value);
                    }
                }
                Out::CloseClient => hub.client = None,
            }
        }
        (writes, writer)
    };
    for text in writes {
        let _ = write_frame(&writer, &text);
    }
}

/// Chrome closed its pipe: it quit or crashed. Drop the client; the next
/// connection starts Chrome again.
fn chrome_gone(shared: &Shared, epoch: u64) {
    let chrome = {
        let mut hub = shared.hub.lock().unwrap();
        if hub
            .chrome
            .as_ref()
            .is_none_or(|chrome| chrome.epoch != epoch)
        {
            return;
        }
        hub.client = None;
        hub.waiters.clear();
        hub.relay.chrome_started();
        hub.chrome.take()
    };
    if let Some(chrome) = chrome {
        reap(chrome.child, CLOSE_GRACE);
    }
}

fn accept(listener: TcpListener, shared: Arc<Shared>, token: Arc<str>) {
    let active = Arc::new(AtomicUsize::new(0));
    while !shared.stopped.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if active.load(Ordering::Acquire) >= MAX_CONNECTIONS {
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                let (shared, token, active) =
                    (Arc::clone(&shared), Arc::clone(&token), Arc::clone(&active));
                let spawned = thread::Builder::new()
                    .name("pithos-host-browser-client".into())
                    .spawn(move || {
                        serve(&shared, &token, stream);
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
                if spawned.is_err() {
                    // The closure, and with it the stream, is dropped.
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(POLL);
            }
            Err(_) => thread::sleep(POLL),
        }
    }
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn refuse(status: u16) -> ErrorResponse {
    let mut response = http::Response::new(None);
    *response.status_mut() = http::StatusCode::from_u16(status).expect("static status");
    response
}

// The handshake callback's error type is tungstenite's `ErrorResponse`, fixed
// by its `Callback` trait; it cannot be boxed here.
#[allow(clippy::result_large_err)]
fn serve(shared: &Arc<Shared>, token: &str, stream: TcpStream) {
    // Accepted sockets can inherit nonblocking mode (e.g. on macOS).
    if stream.set_nonblocking(false).is_err()
        || stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(WRITE_TIMEOUT)).is_err()
    {
        return;
    }
    let _ = stream.set_nodelay(true);
    let (tx, rx) = mpsc::channel::<String>();
    let generation = Cell::new(0);
    let claimed = &generation;
    let callback = move |request: &Request, response: Response| {
        if request.uri().path() != PATH || request.uri().query().is_some() {
            return Err(refuse(404));
        }
        // Browsers always send Origin on WebSocket handshakes; Pi's client
        // never does. This refuses web pages and DNS rebinding outright.
        if request.headers().contains_key(http::header::ORIGIN) {
            return Err(refuse(403));
        }
        let expected = format!("Bearer {token}");
        let authorized = request
            .headers()
            .get(http::header::AUTHORIZATION)
            .is_some_and(|value| same(value.as_bytes(), expected.as_bytes()));
        if !authorized {
            return Err(refuse(401));
        }
        if shared.hub.lock().unwrap().client.is_some() {
            return Err(refuse(409));
        }
        // The human may have quit Chrome; an authorized client starts it again.
        if ensure_chrome(shared).is_err() {
            return Err(refuse(503));
        }
        let mut hub = shared.hub.lock().unwrap();
        if hub.client.is_some() || hub.chrome.is_none() {
            return Err(refuse(409));
        }
        let current = hub.relay.connect();
        hub.client = Some((current, tx));
        claimed.set(current);
        Ok(response)
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_CLIENT_MESSAGE))
        .max_frame_size(Some(MAX_CLIENT_MESSAGE));
    let Ok(mut socket) = tungstenite::accept_hdr_with_config(stream, callback, Some(config)) else {
        return;
    };
    let generation = generation.get();
    if socket.get_mut().set_read_timeout(Some(POLL)).is_err() {
        release(shared, generation);
        return;
    }
    'session: loop {
        if shared.stopped.load(Ordering::Acquire) {
            break;
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                if !from_client(shared, generation, text.as_str(), &mut socket) {
                    break;
                }
            }
            Ok(Message::Binary(_) | Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
        loop {
            match rx.try_recv() {
                Ok(text) => {
                    if socket.send(Message::text(text)).is_err() {
                        break 'session;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                // Chrome went away or the bridge is stopping.
                Err(mpsc::TryRecvError::Disconnected) => break 'session,
            }
        }
    }
    release(shared, generation);
    let _ = socket.close(None);
    let _ = socket.flush();
}

fn from_client(
    shared: &Shared,
    generation: u64,
    text: &str,
    socket: &mut tungstenite::WebSocket<TcpStream>,
) -> bool {
    let (outs, writer) = {
        let mut hub = shared.hub.lock().unwrap();
        if hub.client.as_ref().map(|client| client.0) != Some(generation) {
            return false;
        }
        let outs = hub.relay.on_client(text);
        (
            outs,
            hub.chrome.as_ref().map(|chrome| chrome.writer.clone()),
        )
    };
    for out in outs {
        match out {
            Out::Chrome(text) => match &writer {
                Some(writer) if write_frame(writer, &text).is_ok() => {}
                _ => return false,
            },
            Out::Client(text) => {
                if socket.send(Message::text(text)).is_err() {
                    return false;
                }
            }
            Out::CloseClient => return false,
            Out::Reply(..) => {}
        }
    }
    true
}

fn release(shared: &Shared, generation: u64) {
    let (writes, writer) = {
        let mut hub = shared.hub.lock().unwrap();
        if hub.client.as_ref().map(|client| client.0) == Some(generation) {
            hub.client = None;
        }
        let writes = hub.relay.disconnect(generation);
        (
            writes,
            hub.chrome.as_ref().map(|chrome| chrome.writer.clone()),
        )
    };
    let Some(writer) = writer else { return };
    for out in writes {
        if let Out::Chrome(text) = out {
            let _ = write_frame(&writer, &text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::{Path, PathBuf},
        process::{Command, Stdio},
    };
    use tungstenite::client::IntoClientRequest;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct Fake {
        log: PathBuf,
        launches: Arc<AtomicUsize>,
    }
    impl Launch for Fake {
        fn launch(&self) -> io::Result<Process> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            let mut command = Command::new("python3");
            command
                .arg("-I")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-chrome.py"))
                .arg(&self.log)
                .stdin(Stdio::null());
            super::super::chrome::spawn_with_pipes(command)
        }
    }

    struct Setup {
        _dir: tempfile::TempDir,
        log: PathBuf,
        launches: Arc<AtomicUsize>,
        bridge: Bridge,
    }
    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("chrome.log");
        let launches = Arc::new(AtomicUsize::new(0));
        let bridge = Bridge::start(
            Box::new(Fake {
                log: log.clone(),
                launches: Arc::clone(&launches),
            }),
            TOKEN.into(),
        )
        .unwrap();
        bridge.ensure_chrome().unwrap();
        Setup {
            _dir: dir,
            log,
            launches,
            bridge,
        }
    }
    /// Every message the fake Chrome received, in order.
    fn received(setup: &Setup) -> Vec<Value> {
        std::fs::read_to_string(&setup.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
    fn wait_for(setup: &Setup, what: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = received(setup);
            if what(&log) {
                return log;
            }
            assert!(
                Instant::now() < deadline,
                "fake Chrome never saw it: {log:#?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    type Socket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;
    fn connect(port: u16, headers: &[(&str, &str)]) -> Result<Socket, u16> {
        let mut request = format!("ws://127.0.0.1:{port}{PATH}")
            .into_client_request()
            .unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        match tungstenite::connect(request) {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(error) => panic!("{error}"),
        }
    }
    fn authorized(port: u16) -> Result<Socket, u16> {
        connect(port, &[("Authorization", &format!("Bearer {TOKEN}"))])
    }
    fn send(socket: &mut Socket, value: Value) {
        socket.send(Message::text(value.to_string())).unwrap();
    }
    fn next(socket: &mut Socket) -> Value {
        loop {
            match socket.read().unwrap() {
                Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
                Message::Close(_) => panic!("closed"),
                _ => {}
            }
        }
    }
    fn reply_to(socket: &mut Socket, id: u64) -> Value {
        loop {
            let message = next(socket);
            if message["id"] == id {
                return message;
            }
        }
    }

    #[test]
    fn startup_denies_downloads_before_any_client() {
        let setup = setup();
        let log = wait_for(&setup, |log| log.len() >= 2);
        assert_eq!(log[0]["method"], "Browser.getVersion");
        assert_eq!(log[1]["method"], "Browser.setDownloadBehavior");
        assert_eq!(log[1]["params"], json!({"behavior": "deny"}));
    }

    #[test]
    fn only_a_tokened_originless_cdp_path_is_admitted() {
        let setup = setup();
        let port = setup.bridge.port();
        let bearer = format!("Bearer {TOKEN}");
        let wrong = format!("Bearer {}", "f".repeat(64));
        assert_eq!(connect(port, &[]).err(), Some(401));
        assert_eq!(connect(port, &[("Authorization", &wrong)]).err(), Some(401));
        assert_eq!(connect(port, &[("Authorization", TOKEN)]).err(), Some(401));
        assert_eq!(
            connect(
                port,
                &[("Authorization", &bearer), ("Origin", "http://localhost")]
            )
            .err(),
            Some(403)
        );
        let mut request = format!("ws://127.0.0.1:{port}/json/version")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(http::header::AUTHORIZATION, bearer.parse().unwrap());
        assert!(matches!(
            tungstenite::connect(request),
            Err(tungstenite::Error::Http(response)) if response.status() == 404
        ));
        let mut socket = authorized(port).unwrap();
        // One client at a time.
        assert_eq!(authorized(port).err(), Some(409));
        send(
            &mut socket,
            json!({"id": 1, "method": "Browser.getVersion"}),
        );
        assert_eq!(
            reply_to(&mut socket, 1)["result"]["product"],
            "FakeChrome/1"
        );
        drop(socket);
        // Released: the next client gets in.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut next_client = loop {
            match authorized(port) {
                Ok(socket) => break socket,
                Err(409) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Err(status) => panic!("{status}"),
            }
        };
        send(
            &mut next_client,
            json!({"id": 1, "method": "Browser.getVersion"}),
        );
        assert_eq!(reply_to(&mut next_client, 1)["id"], 1);
    }

    #[test]
    fn pi_sees_only_its_own_tab_and_human_tabs_are_released() {
        let setup = setup();
        let mut socket = authorized(setup.bridge.port()).unwrap();
        send(
            &mut socket,
            json!({"id": 1, "method": "Target.setAutoAttach", "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}}),
        );
        assert!(reply_to(&mut socket, 1)["result"].is_object());
        send(
            &mut socket,
            json!({"id": 2, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
        );
        // The fake announces the new tab before its reply, like Chrome.
        let attached = next(&mut socket);
        assert_eq!(attached["method"], "Target.attachedToTarget");
        assert_eq!(attached["params"]["targetInfo"]["targetId"], "PI-1");
        assert_eq!(reply_to(&mut socket, 2)["result"]["targetId"], "PI-1");
        send(&mut socket, json!({"id": 3, "method": "Target.getTargets"}));
        let targets = reply_to(&mut socket, 3)["result"]["targetInfos"].clone();
        assert_eq!(
            targets,
            json!([{"targetId": "PI-1", "type": "page", "url": "about:blank", "attached": true}])
        );
        // The human's tab was resumed and detached, and never shown.
        let log = wait_for(&setup, |log| {
            log.iter().any(|m| {
                m["method"] == "Target.detachFromTarget" && m["params"]["sessionId"] == "S-HUMAN"
            })
        });
        assert!(log.iter().any(
            |m| m["method"] == "Runtime.runIfWaitingForDebugger" && m["sessionId"] == "S-HUMAN"
        ));
        // Policy refusals answer without reaching Chrome.
        send(
            &mut socket,
            json!({"id": 4, "sessionId": "S-PI-1", "method": "Page.navigate", "params": {"url": "file:///etc/hosts"}}),
        );
        assert!(reply_to(&mut socket, 4)["error"].is_object());
        send(
            &mut socket,
            json!({"id": 5, "method": "Target.closeTarget", "params": {"targetId": "HUMAN"}}),
        );
        assert!(reply_to(&mut socket, 5)["error"].is_object());
        assert!(
            !received(&setup)
                .iter()
                .any(|m| m["method"] == "Page.navigate" || m["method"] == "Target.closeTarget")
        );
        // Leaving stops attaching and lets Pi's tab go.
        drop(socket);
        let log = wait_for(&setup, |log| {
            log.iter().any(|m| {
                m["method"] == "Target.detachFromTarget" && m["params"]["sessionId"] == "S-PI-1"
            })
        });
        assert!(
            log.iter().any(
                |m| m["method"] == "Target.setAutoAttach" && m["params"]["autoAttach"] == false
            )
        );
    }

    #[test]
    fn browser_close_ends_the_client_but_not_chrome() {
        let setup = setup();
        let mut socket = authorized(setup.bridge.port()).unwrap();
        send(&mut socket, json!({"id": 9, "method": "Browser.close"}));
        assert_eq!(reply_to(&mut socket, 9), json!({"id": 9, "result": {}}));
        assert!(matches!(socket.read(), Ok(Message::Close(_)) | Err(_)));
        assert!(setup.bridge.chrome_running());
        assert!(
            !received(&setup)
                .iter()
                .any(|m| m["method"] == "Browser.close")
        );
    }

    #[test]
    fn a_quit_chrome_is_started_again_by_the_next_client() {
        let setup = setup();
        let mut socket = authorized(setup.bridge.port()).unwrap();
        // The human quits Chrome (the fake exits on this test-only method).
        send(
            &mut socket,
            json!({"id": 1, "method": "Runtime.evaluate", "params": {"expression": "fake:quit"}}),
        );
        assert!(
            matches!(socket.read(), Ok(Message::Close(_)) | Err(_)),
            "client dropped when Chrome quits"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while setup.bridge.chrome_running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        let mut socket = authorized(setup.bridge.port()).unwrap();
        send(
            &mut socket,
            json!({"id": 2, "method": "Browser.getVersion"}),
        );
        assert_eq!(
            reply_to(&mut socket, 2)["result"]["product"],
            "FakeChrome/1"
        );
        assert_eq!(setup.launches.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn stopping_the_bridge_closes_chrome() {
        let setup = setup();
        let port = setup.bridge.port();
        let Setup {
            bridge, log, _dir, ..
        } = setup;
        drop(bridge);
        let closed = std::fs::read_to_string(&log).unwrap();
        assert!(closed.contains("\"Browser.close\""), "{closed}");
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    }
}
