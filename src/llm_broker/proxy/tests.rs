use super::*;
use crate::llm_broker::store::{
    AUTH_FILE,
    tests::{fake_codex_jwt, test_dpop_key, test_google_client},
};
use rustls::pki_types::ServerName;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

#[derive(Debug)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| String::from_utf8_lossy(value).into_owned())
    }
}

fn fake_api_server() -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let sender = sender.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(socket);
                let Ok(Some(head)) = http::read_head(&mut reader) else {
                    return;
                };
                let framing = head.body_framing().unwrap();
                let body =
                    http::read_body(&mut BodyReader::new(&mut reader, framing), 1 << 24).unwrap();
                let _ = sender.send(Seen {
                    method: head.method,
                    target: head.target,
                    headers: head.headers,
                    body,
                });
                let mut socket = reader.into_inner();
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n12\r\ndata: {\"ok\":true}\n\n\r\n0\r\n\r\n",
                );
            });
        }
    });
    (base, receiver)
}

/// Fake SSE upstream that sends event 1, waits for `release` signal, then
/// sends event 2 — proves the broker flushes SSE incrementally without waiting
/// for the full upstream body.
fn streaming_sse_server() -> (String, Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Ok((socket, _)) = listener.accept() {
            let mut reader = BufReader::new(socket);
            let head = http::read_head(&mut reader).unwrap().unwrap();
            let framing = head.body_framing().unwrap();
            let _ = http::read_body(&mut BodyReader::new(&mut reader, framing), 1 << 20);
            let mut sock = reader.into_inner();
            let part1 = b"data: chunk-one\n\n";
            let part2 = b"data: chunk-two\n\n";
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                part1.len()
            );
            let _ = sock.write_all(part1);
            let _ = sock.write_all(b"\r\n");
            let _ = sock.flush();
            let _ = rx.recv_timeout(Duration::from_secs(5));
            let _ = write!(sock, "{:x}\r\n", part2.len());
            let _ = sock.write_all(part2);
            let _ = sock.write_all(b"\r\n0\r\n\r\n");
            let _ = sock.flush();
        }
    });
    (base, tx)
}

fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut buf = [0; 5];
                if socket.read_exact(&mut buf).is_ok() {
                    let _ = socket.write_all(&buf);
                }
            });
        }
    });
    address
}

fn temp_store(json: serde_json::Value) -> (tempfile::TempDir, CredentialStore) {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let auth_path = dir.path().join(AUTH_FILE);
    fs::write(&auth_path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600)).unwrap();
    let initial =
        crate::llm_broker::store::parse_auth_json(&fs::read(&auth_path).unwrap()).unwrap();
    (dir, CredentialStore::new(auth_path, initial))
}

fn far_future_creds() -> serde_json::Value {
    let future = refresh::now_ms() + 60 * 60 * 1000;
    serde_json::json!({
        "openai": {
            "type": "oauth",
            "access": "REAL_OPENAI_ACCESS",
            "refresh": "REAL_OPENAI_REFRESH",
            "expires": future,
            "clientId": "cid-openai",
        },
        "openai-codex": {
            "type": "oauth",
            "access": fake_codex_jwt("real-acct-42"),
            "refresh": "REAL_CODEX_REFRESH",
            "expires": future,
            "accountId": "real-acct-42",
        },
        "google-ai-ultra": {
            "type": "oauth",
            "access": "REAL_GOOGLE_ACCESS",
            "refresh": "REAL_GOOGLE_REFRESH",
            "expires": future,
            "dpopKey": test_dpop_key(),
            "client": test_google_client(),
        },
        "anthropic": { "type": "api_key", "key": "REAL_ANTHROPIC_KEY" }
    })
}

fn start_broker(
    creds: serde_json::Value,
    api_base: String,
    refresh_url: String,
    tunnel_override: Option<SocketAddr>,
    intercepted_cap: usize,
    tunnel_cap: usize,
) -> (tempfile::TempDir, Broker) {
    start_broker_with_egress(
        creds,
        api_base,
        refresh_url,
        tunnel_override,
        intercepted_cap,
        tunnel_cap,
        None,
    )
}

fn start_broker_with_egress(
    creds: serde_json::Value,
    api_base: String,
    refresh_url: String,
    tunnel_override: Option<SocketAddr>,
    intercepted_cap: usize,
    tunnel_cap: usize,
    egress_policy: Option<Arc<crate::egress_proxy::EgressPolicy>>,
) -> (tempfile::TempDir, Broker) {
    let (dir, store) = temp_store(creds);
    let broker = Broker::start_with(
        store,
        Upstream {
            openai: api_base.clone(),
            openai_codex: api_base.clone(),
            google_ai_ultra: api_base.clone(),
            anthropic: api_base,
            refresh: RefreshEndpoints {
                openai: refresh_url.clone(),
                openai_codex: refresh_url.clone(),
                google_ai_ultra: refresh_url,
                https_only: false,
            },
            tunnel_override,
            https_only: false,
        },
        intercepted_cap,
        tunnel_cap,
        egress_policy,
    )
    .unwrap();
    (dir, broker)
}

fn proxy_auth(broker: &Broker) -> String {
    format!(
        "Basic {}",
        http::base64(format!("pithos:{}", broker.token()).as_bytes())
    )
}

fn connect(broker: &Broker, authority: &str, auth: Option<&str>) -> (TcpStream, String, String) {
    let mut socket = TcpStream::connect(("127.0.0.1", broker.port())).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = auth {
        request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        if socket.read(&mut byte).unwrap() == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let status = head.lines().next().unwrap_or_default().to_owned();
    (socket, status, head)
}

fn exchange(broker: &Broker, host: &str, request: &[u8]) -> String {
    let (socket, status, _) = connect(broker, &format!("{host}:443"), Some(&proxy_auth(broker)));
    assert_eq!(status, "HTTP/1.1 200 Connection Established");
    let connection = rustls::ClientConnection::new(
        tls::tests::client_config(broker.ca_pem()),
        ServerName::try_from(host.to_string()).unwrap(),
    )
    .unwrap();
    let mut tls = rustls::StreamOwned::new(connection, socket);
    tls.write_all(request).unwrap();
    let mut response = Vec::new();
    let _ = tls.read_to_end(&mut response);
    String::from_utf8_lossy(&response).into_owned()
}

fn nothing_sent(seen: &Receiver<Seen>) -> bool {
    seen.recv_timeout(Duration::from_millis(250)).is_err()
}

#[test]
fn connect_requires_run_token_and_port_443() {
    let (base, _) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);
    let (_, status, head) = connect(&broker, "api.openai.com:443", None);
    assert!(status.starts_with("HTTP/1.1 407"), "{status}");
    assert!(head.contains("Proxy-Authenticate: Basic realm=\"pithos-llm\""));
    let (_, status, _) = connect(&broker, "api.openai.com:8443", Some(&proxy_auth(&broker)));
    assert!(status.starts_with("HTTP/1.1 403"), "{status}");
}

#[test]
fn all_three_providers_inject_real_headers_and_preserve_codex_zstd() {
    let (base, seen) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);

    // 1. OpenAI Responses API
    let resp = exchange(
        &broker,
        "api.openai.com",
        b"POST /v1/responses HTTP/1.1\r\nHost: api.openai.com\r\nAuthorization: Bearer pithos-broker-openai\r\nCookie: c=1\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert!(resp.contains("Transfer-Encoding: chunked"), "{resp}");
    let req = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("POST", "/v1/responses")
    );
    assert_eq!(
        req.header("authorization").as_deref(),
        Some("Bearer REAL_OPENAI_ACCESS")
    );
    assert_eq!(req.header("cookie"), None);

    // 2. OpenAI Codex SSE with Content-Encoding: zstd
    let resp = exchange(
        &broker,
        "chatgpt.com",
        b"POST /backend-api/codex/responses HTTP/1.1\r\nHost: chatgpt.com\r\nAuthorization: Bearer dummy\r\nchatgpt-account-id: pithos-broker\r\nContent-Encoding: zstd\r\nContent-Type: application/json\r\nContent-Length: 4\r\n\r\nZSTD",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let req = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("POST", "/backend-api/codex/responses")
    );
    assert_eq!(
        req.header("chatgpt-account-id").as_deref(),
        Some("real-acct-42")
    );
    assert_eq!(req.header("content-encoding").as_deref(), Some("zstd"));
    assert_eq!(req.body, b"ZSTD");

    // 3. Google AI Ultra (plain Bearer, NO DPoP header on model API calls)
    let resp = exchange(
        &broker,
        "generativelanguage.googleapis.com",
        b"POST /v1beta/interactions:createPerUserQuota HTTP/1.1\r\nHost: generativelanguage.googleapis.com\r\nAuthorization: Bearer pithos-broker-google-ai-ultra\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let req = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("POST", "/v1beta/interactions:createPerUserQuota")
    );
    assert_eq!(
        req.header("authorization").as_deref(),
        Some("Bearer REAL_GOOGLE_ACCESS")
    );
    assert_eq!(req.header("dpop"), None);
}

#[test]
fn usage_requests_get_real_credentials_in_place_of_the_placeholders() {
    let (api, seen) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), api, "http://unused".into(), None, 8, 8);
    for (host, target, access, account) in [
        (
            "generativelanguage.googleapis.com",
            "/v1alpha:getUsagePerUserQuota",
            "REAL_GOOGLE_ACCESS".to_owned(),
            None,
        ),
        (
            "chatgpt.com",
            "/backend-api/wham/usage",
            fake_codex_jwt("real-acct-42"),
            Some("real-acct-42"),
        ),
    ] {
        let account_header = account.map_or("", |_| "chatgpt-account-id: pithos-broker\r\n");
        let reply = exchange(
            &broker,
            host,
            format!(
                "GET {target} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nAuthorization: Bearer placeholder\r\n{account_header}\r\n"
            )
            .as_bytes(),
        );
        assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
        let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("GET", target)
        );
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {access}"))
        );
        assert_eq!(request.header("chatgpt-account-id").as_deref(), account);
        assert!(request.body.is_empty());
    }
}

#[test]
fn codex_websocket_upgrade_returns_426_and_disallowed_paths_return_403() {
    let (base, seen) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);

    let ws_resp = exchange(
        &broker,
        "chatgpt.com",
        b"GET /backend-api/codex/responses HTTP/1.1\r\nHost: chatgpt.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
    );
    assert!(ws_resp.starts_with("HTTP/1.1 426"), "{ws_resp}");

    for (host, req) in [
        (
            "api.openai.com",
            &b"GET /v1/files HTTP/1.1\r\nHost: api.openai.com\r\n\r\n"[..],
        ),
        (
            "chatgpt.com",
            b"GET /backend-api/me HTTP/1.1\r\nHost: chatgpt.com\r\n\r\n",
        ),
        (
            "api.anthropic.com",
            b"GET /v1/models HTTP/1.1\r\nHost: api.anthropic.com\r\n\r\n",
        ),
        (
            "generativelanguage.googleapis.com",
            b"GET /v1beta/files HTTP/1.1\r\nHost: generativelanguage.googleapis.com\r\n\r\n",
        ),
    ] {
        let resp = exchange(&broker, host, req);
        assert!(resp.starts_with("HTTP/1.1 403"), "{host}: {resp}");
    }
    assert!(nothing_sent(&seen));
}

/// A client that sends its whole body before it reads must still get the whole
/// answer, even when the broker rejects the request without reading that body.
#[test]
fn rejection_reaches_a_client_that_is_still_sending_its_body() {
    const BODY_BYTES: usize = 8 * 1024 * 1024;
    let (base, seen) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);

    let host = "generativelanguage.googleapis.com";
    let mut request = format!(
        "POST /v1beta/files HTTP/1.1\r\nHost: {host}\r\nContent-Length: {BODY_BYTES}\r\n\r\n"
    )
    .into_bytes();
    request.resize(request.len() + BODY_BYTES, b'x');

    let resp = exchange(&broker, host, &request);
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
    let (head, body) = resp.split_once("\r\n\r\n").expect("complete response head");
    let declared: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .expect("Content-Length")
        .parse()
        .unwrap();
    assert_eq!(body.len(), declared, "{resp}");
    assert!(nothing_sent(&seen));
}

#[test]
fn sse_chunks_stream_incrementally_before_upstream_finishes() {
    let (base, release) = streaming_sse_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);
    let (socket, status, _) = connect(&broker, "api.openai.com:443", Some(&proxy_auth(&broker)));
    assert_eq!(status, "HTTP/1.1 200 Connection Established");
    let connection = rustls::ClientConnection::new(
        tls::tests::client_config(broker.ca_pem()),
        ServerName::try_from("api.openai.com".to_string()).unwrap(),
    )
    .unwrap();
    let mut tls = rustls::StreamOwned::new(connection, socket);
    tls.write_all(
        b"POST /v1/responses HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: 2\r\n\r\n{}",
    )
    .unwrap();
    tls.flush().unwrap();

    // Read until chunk-one arrives BEFORE releasing chunk-two on the server.
    let mut received = String::new();
    let mut buf = [0_u8; 512];
    while !received.contains("data: chunk-one") {
        let n = tls.read(&mut buf).unwrap();
        assert!(n > 0, "stream ended before chunk-one: {received}");
        received.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    assert!(!received.contains("data: chunk-two"));
    release.send(()).unwrap();
    tls.read_to_string(&mut received).unwrap();
    assert!(received.contains("data: chunk-two"), "{received}");
    assert!(received.ends_with("0\r\n\r\n"), "{received}");
}

#[test]
fn expired_google_token_refreshes_with_dpop_before_forwarding_and_failure_is_clear() {
    let (api_base, seen) = fake_api_server();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let refresh_url = format!("http://{}/token", listener.local_addr().unwrap());
    thread::spawn(move || {
        for (i, socket) in listener.incoming().flatten().enumerate() {
            let mut reader = BufReader::new(socket);
            let head = http::read_head(&mut reader).unwrap().unwrap();
            let framing = head.body_framing().unwrap();
            let _ = http::read_body(&mut BodyReader::new(&mut reader, framing), 65536);
            if i == 0 {
                assert!(head.header("dpop").is_some());
                let _ = http::respond(
                    reader.get_mut(),
                    400,
                    &[("DPoP-Nonce", "fresh-n1")],
                    br#"{"error":"use_dpop_nonce"}"#,
                );
            } else if i == 1 {
                let _ = http::respond(
                    reader.get_mut(),
                    200,
                    &[("DPoP-Nonce", "fresh-n2")],
                    br#"{"access_token":"FRESH_GOOGLE_ACCESS","expires_in":3600}"#,
                );
            } else {
                let _ = http::respond(
                    reader.get_mut(),
                    401,
                    &[],
                    br#"{"error":"invalid_grant","error_description":"NEVER_ECHO_THIS"}"#,
                );
            }
        }
    });

    let (dir, broker) = start_broker(
        serde_json::json!({
            "google-ai-ultra": {
                "type": "oauth",
                "access": "STALE_GOOGLE_ACCESS",
                "refresh": "GOOGLE_REFRESH_SECRET",
                "expires": 0,
                "dpopKey": test_dpop_key(),
                "client": test_google_client(),
            },
            "openai": {
                "type": "oauth",
                "access": "STALE_OPENAI_ACCESS",
                "refresh": "OPENAI_REFRESH_SECRET",
                "expires": 0,
                "clientId": "cid-1",
            }
        }),
        api_base,
        refresh_url,
        None,
        32,
        256,
    );

    // Google refresh succeeds and forwards the new Bearer token.
    let resp = exchange(
        &broker,
        "generativelanguage.googleapis.com",
        b"POST /v1beta/interactions:createPerUserQuota HTTP/1.1\r\nHost: generativelanguage.googleapis.com\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let req = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        req.header("authorization").as_deref(),
        Some("Bearer FRESH_GOOGLE_ACCESS")
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join(AUTH_FILE)).unwrap()).unwrap();
    assert_eq!(saved["google-ai-ultra"]["access"], "FRESH_GOOGLE_ACCESS");
    assert_eq!(saved["google-ai-ultra"]["dpopNonce"], "fresh-n2");

    // OpenAI refresh fails -> 401 JSON naming provider and re-login command,
    // without echoing secrets or upstream error_description.
    let resp = exchange(
        &broker,
        "api.openai.com",
        b"POST /v1/responses HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
    assert!(resp.contains("openai"), "{resp}");
    assert!(resp.contains("/login"), "{resp}");
    assert!(resp.contains("pithos auth import --from-project"), "{resp}");
    assert!(!resp.contains("NEVER_ECHO_THIS"), "{resp}");
    assert!(!resp.contains("OPENAI_REFRESH_SECRET"), "{resp}");
    assert!(nothing_sent(&seen));
}

#[test]
fn non_llm_hosts_blind_tunnel_with_public_ip_guard_and_separate_cap() {
    let (base, _) = fake_api_server();
    // 1. Private/loopback destinations are refused when no test tunnel_override is set.
    let (_dir1, guarded) = start_broker(far_future_creds(), base.clone(), base.clone(), None, 1, 1);
    for blocked in ["127.0.0.1:443", "169.254.169.254:443", "[::1]:443"] {
        let (_, status, _) = connect(&guarded, blocked, Some(&proxy_auth(&guarded)));
        assert!(status.starts_with("HTTP/1.1 403"), "{blocked}: {status}");
    }

    // 2. Separate connection caps: filling tunnel_cap (1) returns 503 for a
    // second tunnel while an intercepted LLM call still succeeds, and
    // auth.openai.com / oauth2.googleapis.com blind-tunnel untouched.
    let echo = echo_server();
    let (_dir2, broker) = start_broker(far_future_creds(), base.clone(), base, Some(echo), 1, 1);
    let (mut t1, status1, _) = connect(&broker, "auth.openai.com:443", Some(&proxy_auth(&broker)));
    assert_eq!(status1, "HTTP/1.1 200 Connection Established");

    // Second blind tunnel hits tunnel_cap = 1 -> 503.
    let (_, status2, _) = connect(
        &broker,
        "oauth2.googleapis.com:443",
        Some(&proxy_auth(&broker)),
    );
    assert!(status2.starts_with("HTTP/1.1 503"), "{status2}");

    // Intercepted LLM call uses its own cap -> still succeeds while t1 is open!
    let resp = exchange(
        &broker,
        "api.openai.com",
        b"POST /v1/responses HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");

    // Verify blind tunnel t1 echoed raw bytes untouched.
    t1.write_all(b"hello").unwrap();
    let mut echoed = [0; 5];
    t1.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"hello");
}

#[test]
fn http_1_0_connect_works_for_python_clients() {
    let (base, _) = fake_api_server();
    let echo = echo_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, Some(echo), 32, 256);
    let mut socket = TcpStream::connect(("127.0.0.1", broker.port())).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = format!(
        "CONNECT pypi.org:443 HTTP/1.0\r\nProxy-Authorization: {}\r\n\r\n",
        proxy_auth(&broker)
    );
    socket.write_all(request.as_bytes()).unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        if socket.read(&mut byte).unwrap() == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    assert!(
        head.starts_with("HTTP/1.1 200 Connection Established"),
        "{head}"
    );
    socket.write_all(b"pipok").unwrap();
    let mut echoed = [0; 5];
    socket.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"pipok");
}

#[test]
fn upstream_401_marks_token_stale_so_next_request_refreshes() {
    let old_jwt = fake_codex_jwt("acct-old");
    let new_jwt = fake_codex_jwt("acct-refreshed");
    let expected_new_auth = format!("Bearer {new_jwt}");

    // Fake Codex API: returns 401 unless it sees the refreshed Bearer token.
    let api_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_base = format!("http://{}", api_listener.local_addr().unwrap());
    let expected_for_api = expected_new_auth.clone();
    thread::spawn(move || {
        for socket in api_listener.incoming().flatten() {
            let expected = expected_for_api.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(socket);
                let Ok(Some(head)) = http::read_head(&mut reader) else {
                    return;
                };
                let framing = head.body_framing().unwrap();
                let _ = http::read_body(&mut BodyReader::new(&mut reader, framing), 65536);
                let auth = head
                    .header("authorization")
                    .map(|v| String::from_utf8_lossy(v).into_owned());
                if auth.as_deref() == Some(expected.as_str()) {
                    assert_eq!(
                        head.header("chatgpt-account-id"),
                        Some(b"acct-refreshed".as_slice())
                    );
                    let _ = http::respond(
                        reader.get_mut(),
                        200,
                        &[("Content-Type", "text/event-stream")],
                        b"data: ok\n\n",
                    );
                } else {
                    let _ = http::respond(
                        reader.get_mut(),
                        401,
                        &[("Content-Type", "application/json")],
                        br#"{"error":{"message":"Your authentication token has expired"}}"#,
                    );
                }
            });
        }
    });

    // Fake token server: returns the refreshed Codex JWT.
    let token_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let refresh_url = format!("http://{}/token", token_listener.local_addr().unwrap());
    let jwt_for_token = new_jwt.clone();
    thread::spawn(move || {
        if let Ok((socket, _)) = token_listener.accept() {
            let mut reader = BufReader::new(socket);
            let head = http::read_head(&mut reader).unwrap().unwrap();
            let framing = head.body_framing().unwrap();
            let _ = http::read_body(&mut BodyReader::new(&mut reader, framing), 65536);
            let body = serde_json::json!({
                "access_token": jwt_for_token,
                "refresh_token": "codex-refresh-rotated",
                "expires_in": 3600
            })
            .to_string();
            let _ = http::respond(reader.get_mut(), 200, &[], body.as_bytes());
        }
    });

    // Token has far-future `expires`, yet was revoked upstream.
    let far_future = refresh::now_ms() + 30 * 24 * 60 * 60 * 1000;
    let (dir, broker) = start_broker(
        serde_json::json!({
            "openai-codex": {
                "type": "oauth",
                "access": old_jwt,
                "refresh": "codex-refresh-initial",
                "expires": far_future,
                "accountId": "acct-old",
            }
        }),
        api_base,
        refresh_url,
        None,
        32,
        256,
    );

    let req = b"POST /backend-api/codex/responses HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Length: 2\r\n\r\n{}";
    // First call gets upstream 401 and marks old_jwt stale.
    let first = exchange(&broker, "chatgpt.com", req);
    assert!(first.starts_with("HTTP/1.1 401"), "{first}");

    // Next call refreshes despite far-future `expires` and succeeds with 200.
    let second = exchange(&broker, "chatgpt.com", req);
    assert!(second.starts_with("HTTP/1.1 200 OK"), "{second}");
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join(AUTH_FILE)).unwrap()).unwrap();
    assert_eq!(saved["openai-codex"]["access"], new_jwt);
    assert_eq!(saved["openai-codex"]["accountId"], "acct-refreshed");
}

#[test]
fn anthropic_requests_swap_the_placeholder_key_for_one_real_bearer_header() {
    let (base, seen) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);
    let resp = exchange(
        &broker,
        "api.anthropic.com",
        b"POST /v1/messages?beta=true HTTP/1.1\r\nHost: api.anthropic.com\r\nX-Api-Key: pithos-broker-anthropic\r\nanthropic-version: 2023-06-01\r\nanthropic-beta: some-beta\r\nanthropic-workspace-id: wrkspc_1\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    let req = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("POST", "/v1/messages?beta=true")
    );
    assert_eq!(
        req.header("authorization").as_deref(),
        Some("Bearer REAL_ANTHROPIC_KEY")
    );
    assert_eq!(req.header("x-api-key"), None);
    for (name, value) in [
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "some-beta"),
        ("anthropic-workspace-id", "wrkspc_1"),
    ] {
        assert_eq!(req.header(name).as_deref(), Some(value));
    }
}

#[test]
fn rejected_anthropic_key_relays_upstream_401_until_the_host_file_has_a_new_key() {
    // Accepts only NEW_KEY; anything else gets Anthropic's own 401.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let mut reader = BufReader::new(socket);
            let Ok(Some(head)) = http::read_head(&mut reader) else {
                continue;
            };
            let framing = head.body_framing().unwrap();
            let _ = http::read_body(&mut BodyReader::new(&mut reader, framing), 65536);
            let (status, body) = match head.header("authorization") {
                Some(b"Bearer NEW_KEY") => (200, "ok"),
                _ => (401, "invalid api key"),
            };
            let _ = http::respond(reader.get_mut(), status, &[], body.as_bytes());
        }
    });
    let creds = |key: &str| serde_json::json!({ "anthropic": { "type": "api_key", "key": key } });
    let (dir, broker) = start_broker(
        creds("OLD_KEY"),
        base,
        "http://127.0.0.1:1/never-called".into(),
        None,
        8,
        8,
    );
    let send = || {
        exchange(
            &broker,
            "api.anthropic.com",
            b"POST /v1/messages HTTP/1.1\r\nHost: api.anthropic.com\r\nContent-Length: 2\r\n\r\n{}",
        )
    };
    let auth_path = dir.path().join(AUTH_FILE);
    let before = fs::read(&auth_path).unwrap();
    for _ in 0..2 {
        let resp = send();
        assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
        assert!(resp.contains("invalid api key"), "{resp}");
    }
    assert_eq!(fs::read(&auth_path).unwrap(), before);

    fs::write(&auth_path, creds("NEW_KEY").to_string()).unwrap();
    let resp = send();
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
}

#[test]
fn container_artifacts_never_contain_google_client_or_secrets() {
    let (base, _) = fake_api_server();
    let (_dir, broker) = start_broker(far_future_creds(), base.clone(), base, None, 32, 256);
    let staging = tempfile::tempdir().unwrap();
    let dummy = crate::llm_broker::store::dummy_auth_json(&ProviderId::ALL);
    let ca_path = staging.path().join("llm-ca.pem");
    let auth_path = staging.path().join("llm-auth.json");
    fs::write(&ca_path, broker.ca_pem()).unwrap();
    fs::write(&auth_path, &dummy).unwrap();

    let session = crate::llm_broker::LlmSession::Ready(crate::llm_broker::Ready {
        broker,
        files: staging,
    });

    let mut exposed = String::new();
    for (k, v) in session.environment() {
        exposed.push_str(&k);
        exposed.push('=');
        exposed.push_str(&v);
        exposed.push('\n');
    }
    for (host_path, container_target) in session.mounts() {
        exposed.push_str(container_target);
        exposed.push('\n');
        exposed.push_str(&fs::read_to_string(host_path).unwrap());
        exposed.push('\n');
    }

    let client = test_google_client();
    let dpop = test_dpop_key();
    for secret in [
        client.id.as_str(),
        client.secret.as_str(),
        dpop.d.as_str(),
        "REAL_OPENAI_ACCESS",
        "REAL_OPENAI_REFRESH",
        "REAL_CODEX_REFRESH",
        "real-acct-42",
        "REAL_GOOGLE_ACCESS",
        "REAL_GOOGLE_REFRESH",
        "REAL_ANTHROPIC_KEY",
    ] {
        assert!(
            !exposed.contains(secret),
            "container env/mounts leaked {secret}"
        );
    }
}

#[test]
fn llm_broker_enforces_egress_policy_on_blind_tunnels_while_keeping_llm_and_login_hosts() {
    let (base, _) = fake_api_server();
    let echo = echo_server();
    let policy = Arc::new(crate::egress_proxy::EgressPolicy::new(
        vec![
            crate::config::DomainPattern::parse("docs.rs").unwrap(),
            crate::config::DomainPattern::parse("auth.openai.com").unwrap(),
        ],
        true,
        None,
    ));
    let (_dir, broker) = start_broker_with_egress(
        far_future_creds(),
        base.clone(),
        base,
        Some(echo),
        8,
        8,
        Some(Arc::clone(&policy)),
    );
    let auth = proxy_auth(&broker);

    // Intercepted LLM inference endpoint still works.
    let ok = exchange(
        &broker,
        "api.openai.com",
        b"POST /v1/responses HTTP/1.1\r\nHost: api.openai.com\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");

    // Disallowed path on LLM host still gets LLM broker 403 (not blind-tunneled).
    let llm_403 = exchange(
        &broker,
        "api.openai.com",
        b"GET /v1/models HTTP/1.1\r\nHost: api.openai.com\r\n\r\n",
    );
    assert!(llm_403.starts_with("HTTP/1.1 403"), "{llm_403}");

    // Allowlisted host and LLM /login host blind-tunnel cleanly.
    for host in ["docs.rs:443", "auth.openai.com:443"] {
        let (mut s, status, _) = connect(&broker, host, Some(&auth));
        assert_eq!(status, "HTTP/1.1 200 Connection Established", "{host}");
        s.write_all(b"hello").unwrap();
        let mut buf = [0; 5];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    // Unlisted host and GitHub-brokered host are denied with 403 and recorded.
    for blocked in ["evil.example:443", "github.com:443"] {
        let (_, status, _) = connect(&broker, blocked, Some(&auth));
        assert!(status.starts_with("HTTP/1.1 403"), "{blocked}: {status}");
    }
    let summary = policy.summary_lines().join("\n");
    assert!(summary.contains("evil.example (1x)"), "{summary}");
    assert!(summary.contains("github.com (1x)"), "{summary}");
}
