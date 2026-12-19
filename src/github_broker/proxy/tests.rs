use super::*;
use rustls::pki_types::ServerName;
use std::{
    io::BufRead,
    sync::mpsc::{self, Receiver},
};

const SECRET: &str = "github_pat_SECRET";

/// What the fake GitHub saw.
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

/// A plain-HTTP stand-in for github.com and api.github.com.
fn fake_github() -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { return };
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
                    b"HTTP/1.1 201 Created\r\nX-Upstream: yes\r\nContent-Length: 11\r\nConnection: close\r\n\r\nupstream ok",
                );
            });
        }
    });
    (base, receiver)
}

fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut buf = [0; 5];
            if socket.read_exact(&mut buf).is_ok() {
                let _ = socket.write_all(&buf);
            }
        }
    });
    address
}

fn broker(push: &[&str]) -> (Broker, Receiver<Seen>) {
    let (base, seen) = fake_github();
    let broker = Broker::start_with(
        SECRET.into(),
        PushRules::new(push.iter().map(|p| p.to_string()).collect()),
        Upstream {
            git: base.clone(),
            api: base,
            tunnel: Some(echo_server()),
            https_only: false,
        },
    )
    .unwrap();
    (broker, seen)
}

fn proxy_auth(broker: &Broker) -> String {
    format!(
        "Basic {}",
        http::base64(format!("pithos:{}", broker.token()).as_bytes())
    )
}

/// Send a CONNECT; return the socket and the proxy's status line.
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

/// One HTTPS request through the broker; the whole raw response.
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
    seen.recv_timeout(Duration::from_millis(300)).is_err()
}

#[test]
fn connect_needs_the_run_token() {
    let (broker, _) = broker(&[]);
    let (_, status, head) = connect(&broker, "github.com:443", None);
    assert!(status.starts_with("HTTP/1.1 407"), "{status}");
    assert!(head.contains("Proxy-Authenticate: Basic realm=\"pithos-github\""));
    let wrong = format!("Basic {}", http::base64(b"pithos:not-the-token"));
    let (_, status, _) = connect(&broker, "github.com:443", Some(&wrong));
    assert!(status.starts_with("HTTP/1.1 407"), "{status}");
    let lower = proxy_auth(&broker).replacen("Basic", "basic", 1);
    let (_, status, _) = connect(&broker, "GitHub.com:443", Some(&lower));
    assert_eq!(status, "HTTP/1.1 200 Connection Established");
}

#[test]
fn only_github_hosts_are_reachable() {
    let (broker, _) = broker(&[]);
    let auth = proxy_auth(&broker);
    for authority in [
        "example.com:443",
        "github.com:22",
        "gist.github.com:443",
        "uploads.github.com:443",
        "github.com",
    ] {
        let (_, status, _) = connect(&broker, authority, Some(&auth));
        assert!(status.starts_with("HTTP/1.1 403"), "{authority}: {status}");
    }
    let mut socket = TcpStream::connect(("127.0.0.1", broker.port())).unwrap();
    socket
        .write_all(b"GET http://github.com/ HTTP/1.1\r\nHost: github.com\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 405"), "{response}");
}

#[test]
fn download_hosts_are_tunneled_without_interception() {
    let (broker, _) = broker(&[]);
    let (mut socket, status, _) = connect(
        &broker,
        "codeload.github.com:443",
        Some(&proxy_auth(&broker)),
    );
    assert_eq!(status, "HTTP/1.1 200 Connection Established");
    socket.write_all(b"hello").unwrap();
    let mut echoed = [0; 5];
    socket.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"hello");
}

#[test]
fn git_fetches_carry_the_host_token_and_nothing_of_the_clients() {
    let (broker, seen) = broker(&[]);
    let response = exchange(
        &broker,
        "github.com",
        b"GET /o/r.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: github.com\r\nUser-Agent: git/2.39.5\r\nAuthorization: Basic eC1hY2Nlc3MtdG9rZW46cGl0aG9zLWJyb2tlcg==\r\nCookie: a=b\r\nGit-Protocol: version=2\r\n\r\n",
    );
    assert!(
        response.starts_with("HTTP/1.1 201 Created\r\n"),
        "{response}"
    );
    assert!(response.contains("X-Upstream: yes\r\n") || response.contains("x-upstream: yes\r\n"));
    assert!(response.ends_with("upstream ok"));
    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("GET", "/o/r.git/info/refs?service=git-upload-pack")
    );
    let expected = format!(
        "Basic {}",
        http::base64(format!("x-access-token:{SECRET}").as_bytes())
    );
    assert_eq!(
        request.header("authorization").as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(request.header("user-agent").as_deref(), Some("git/2.39.5"));
    assert_eq!(request.header("git-protocol").as_deref(), Some("version=2"));
    assert_eq!(request.header("cookie"), None);
    assert_eq!(request.header("proxy-authorization"), None);
    assert_eq!(
        request
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .count(),
        1
    );
}

#[test]
fn the_web_ui_and_lfs_are_denied() {
    let (broker, seen) = broker(&[]);
    for request in [
        &b"GET /login HTTP/1.1\r\nHost: github.com\r\n\r\n"[..],
        b"POST /o/r.git/info/lfs/objects/batch HTTP/1.1\r\nHost: github.com\r\nContent-Length: 2\r\n\r\n{}",
    ] {
        let response = exchange(&broker, "github.com", request);
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(response.contains("pithos github broker: only git fetch and push"));
    }
    assert!(nothing_sent(&seen));
}

fn pkt(line: &str) -> String {
    format!("{:04x}{line}", line.len() + 4)
}

fn push_body(refname: &str) -> Vec<u8> {
    let zero = "0".repeat(40);
    let new = "1".repeat(40);
    let mut body = pkt(&format!(
        "{zero} {new} {refname}\0report-status side-band-64k agent=git/2\n"
    ))
    .into_bytes();
    body.extend_from_slice(b"0000PACK-BYTES-THAT-ARE-NOT-PARSED");
    body
}

fn chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in body.chunks(7) {
        out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        out.extend_from_slice(part);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

#[test]
fn allowed_pushes_stream_the_whole_body_upstream() {
    let (broker, seen) = broker(&["pithos-clone-*"]);
    let body = push_body("refs/heads/pithos-clone-ab12");
    let mut request = b"POST /o/r.git/git-receive-pack HTTP/1.1\r\nHost: github.com\r\nTransfer-Encoding: chunked\r\nContent-Type: application/x-git-receive-pack-request\r\nExpect: 100-continue\r\n\r\n".to_vec();
    request.extend(chunked(&body));
    let response = exchange(&broker, "github.com", &request);
    assert!(
        response.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201"),
        "{response}"
    );
    let upstream = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(upstream.body, body);
    assert_eq!(upstream.header("expect"), None);
}

#[test]
fn fetches_stream_the_whole_body_upstream() {
    let (broker, seen) = broker(&[]);
    let body = b"0011command=fetch0001000ddone\n0000".repeat(4096);
    let mut request = b"POST /o/r.git/git-upload-pack HTTP/1.1\r\nHost: github.com\r\nTransfer-Encoding: chunked\r\nContent-Type: application/x-git-upload-pack-request\r\n\r\n".to_vec();
    request.extend(chunked(&body));
    let response = exchange(&broker, "github.com", &request);
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    let upstream = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(upstream.target, "/o/r.git/git-upload-pack");
    assert_eq!(upstream.body, body);
    assert_eq!(
        upstream.header("authorization"),
        Some(format!(
            "Basic {}",
            http::base64(format!("x-access-token:{SECRET}").as_bytes())
        ))
    );
}

#[test]
fn refused_pushes_are_reported_per_ref_and_never_sent() {
    let (broker, seen) = broker(&["pithos-clone-*"]);
    for refname in ["refs/heads/main", "refs/tags/v1"] {
        let body = push_body(refname);
        let mut request = format!(
            "POST /o/r/git-receive-pack HTTP/1.1\r\nHost: github.com\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend(&body);
        let response = exchange(&broker, "github.com", &request);
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.contains("application/x-git-receive-pack-result"));
        assert!(
            response.contains(&format!("ng {refname} pithos: ")),
            "{response}"
        );
    }
    assert!(nothing_sent(&seen));
}

#[test]
fn api_reads_and_listed_writes_carry_a_bearer_token() {
    let (broker, seen) = broker(&[]);
    let response = exchange(
        &broker,
        "api.github.com",
        b"GET /user HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token pithos-broker\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {SECRET}"))
    );

    let body = r#"{"title":"t","head":"pithos-clone-1","base":"main"}"#;
    let response = exchange(
        &broker,
        "api.github.com",
        format!("POST /repos/o/r/pulls HTTP/1.1\r\nHost: api.github.com\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes(),
    );
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(request.body, body.as_bytes());
    assert_eq!(
        request.header("content-length"),
        Some(body.len().to_string())
    );
}

#[test]
fn api_merges_and_unlisted_mutations_are_denied() {
    let (broker, seen) = broker(&[]);
    let response = exchange(&broker, "api.github.com", b"PUT /repos/o/r/pulls/1/merge HTTP/1.1\r\nHost: api.github.com\r\nContent-Length: 2\r\n\r\n{}");
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(response.contains(
        "\"message\":\"pithos github broker: PUT /repos/o/r/pulls/1/merge is not allowed"
    ));
    let query = serde_json::json!({ "query": "mutation { mergePullRequest(input: {}) { clientMutationId } }" }).to_string();
    let response = exchange(
        &broker,
        "api.github.com",
        format!(
            "POST /graphql HTTP/1.1\r\nHost: api.github.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{query}",
            query.len()
        )
        .as_bytes(),
    );
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(response.contains("mergePullRequest"));
    assert!(nothing_sent(&seen));

    let query =
        serde_json::json!({ "query": "mutation { addComment(input: {}) { clientMutationId } }" })
            .to_string();
    let response = exchange(
        &broker,
        "api.github.com",
        format!(
            "POST /graphql HTTP/1.1\r\nHost: api.github.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{query}",
            query.len()
        )
        .as_bytes(),
    );
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(5)).unwrap().body,
        query.as_bytes()
    );
}

#[test]
fn smuggling_shaped_requests_are_refused() {
    let (broker, seen) = broker(&[]);
    let response = exchange(
        &broker,
        "api.github.com",
        b"POST /repos/o/r/pulls HTTP/1.1\r\nHost: api.github.com\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    let response = exchange(
        &broker,
        "api.github.com",
        b"POST /graphql HTTP/1.1\r\nHost: api.github.com\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(response.starts_with("HTTP/1.1 415"), "{response}");
    assert!(nothing_sent(&seen));
}

#[test]
fn oversized_bodies_get_413_and_malformed_ones_400() {
    let (broker, seen) = broker(&[]);
    // A declared length over the limit is refused before any body is read.
    let response = exchange(
        &broker,
        "api.github.com",
        format!("POST /graphql HTTP/1.1\r\nHost: api.github.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", MAX_GRAPHQL_BODY + 1).as_bytes(),
    );
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    let response = exchange(
        &broker,
        "api.github.com",
        b"POST /repos/o/r/pulls HTTP/1.1\r\nHost: api.github.com\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n{}\r\n0\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(nothing_sent(&seen));
}

#[test]
fn stopping_the_broker_closes_its_port() {
    let (broker, _) = broker(&[]);
    let port = broker.port();
    drop(broker);
    let refused = TcpStream::connect(("127.0.0.1", port))
        .and_then(|mut socket| {
            socket.set_read_timeout(Some(Duration::from_secs(2)))?;
            socket.write_all(b"CONNECT github.com:443 HTTP/1.1\r\n\r\n")?;
            let mut line = String::new();
            BufReader::new(socket).read_line(&mut line)?;
            Ok(line)
        })
        .map_or(true, |line| line.is_empty());
    assert!(refused);
}

#[test]
fn targets_that_name_another_host_never_get_the_token() {
    let (broker, seen) = broker(&[]);
    for target in [
        ".attacker.example/steal",
        "@127.0.0.1:1/x",
        "//attacker.example/x",
        "*",
    ] {
        for host in ["api.github.com", "github.com"] {
            let response = exchange(
                &broker,
                host,
                format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes(),
            );
            assert!(
                response.starts_with("HTTP/1.1 403"),
                "{host} {target}: {response}"
            );
        }
    }
    let query = serde_json::json!({ "query": "{ viewer { login } }" }).to_string();
    for (target, content_type) in [
        ("/graphql?query=x", "application/json"),
        ("/graphql", "text/plain"),
    ] {
        let response = exchange(
            &broker,
            "api.github.com",
            format!("POST {target} HTTP/1.1\r\nHost: api.github.com\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{query}", query.len()).as_bytes(),
        );
        assert!(
            response.starts_with("HTTP/1.1 403") || response.starts_with("HTTP/1.1 415"),
            "{target}: {response}"
        );
    }
    assert!(nothing_sent(&seen));
}
