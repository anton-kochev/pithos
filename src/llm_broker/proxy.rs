//! The per-run LLM HTTPS proxy. Intercepts only configured LLM API hosts with
//! a per-run `NameConstraints` CA, refreshes tokens on the host, injects real
//! credentials, and streams SSE responses back. Other `:443` hosts are
//! blind-tunneled to verified public IPs under a separate higher connection cap.

use super::{
    policy::{self, LlmRoute},
    refresh::{self, RefreshEndpoints},
    store::{CredentialStore, OAuthCredential, ProviderId},
};
use crate::egress_proxy::EgressPolicy;
use crate::https_broker::{
    connect::{
        self, CONNECT_TIMEOUT, ConnectRequest, IDLE_TIMEOUT, POLL_INTERVAL, Slots, Tls,
        TunnelOutcome,
    },
    http::{self, BodyReader, Framing, Head},
    tls,
};
use std::{
    collections::BTreeSet,
    io::{self, BufReader},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

const MAX_INTERCEPTED_CONNECTIONS: usize = 32;
/// Separate higher cap for blind-tunneled HTTPS traffic (`npm`, `dotnet`,
/// `cargo`, `pip`, `curl`, `pi.dev`, `/login`) so package installs cannot
/// choke or starve intercepted LLM calls.
const MAX_TUNNEL_CONNECTIONS: usize = 256;
const ERROR_PREFIX: &str = "pithos llm broker";
const REALM: &str = "pithos-llm";

/// Where intercepted requests and token refreshes go. Tests point these at
/// local fakes.
pub(crate) struct Upstream {
    pub(crate) openai: String,
    pub(crate) openai_codex: String,
    pub(crate) google_ai_ultra: String,
    pub(crate) anthropic: String,
    pub(crate) refresh: RefreshEndpoints,
    pub(crate) tunnel_override: Option<SocketAddr>,
    pub(crate) https_only: bool,
}

impl Upstream {
    fn production() -> Self {
        Self {
            openai: "https://api.openai.com".into(),
            openai_codex: "https://chatgpt.com".into(),
            google_ai_ultra: "https://generativelanguage.googleapis.com".into(),
            anthropic: "https://api.anthropic.com".into(),
            refresh: RefreshEndpoints::production(),
            tunnel_override: None,
            https_only: true,
        }
    }

    fn base_url(&self, provider: ProviderId) -> &str {
        match provider {
            ProviderId::OpenAi => &self.openai,
            ProviderId::OpenAiCodex => &self.openai_codex,
            ProviderId::GoogleAiUltra => &self.google_ai_ultra,
            ProviderId::Anthropic => &self.anthropic,
        }
    }
}

struct Shared {
    proxy_credentials: String,
    store: CredentialStore,
    intercepted: BTreeSet<ProviderId>,
    intercepted_slots: Arc<Slots>,
    tunnel_slots: Arc<Slots>,
    tls: Arc<rustls::ServerConfig>,
    agent: ureq::Agent,
    upstream: Upstream,
    egress_policy: Option<Arc<EgressPolicy>>,
}

pub(crate) struct Broker {
    token: String,
    ca_pem: String,
    port: u16,
    stopped: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}

impl Broker {
    pub(crate) fn start(
        store: CredentialStore,
        egress_policy: Option<Arc<EgressPolicy>>,
    ) -> io::Result<Self> {
        Self::start_with(
            store,
            Upstream::production(),
            MAX_INTERCEPTED_CONNECTIONS,
            MAX_TUNNEL_CONNECTIONS,
            egress_policy,
        )
    }

    pub(crate) fn start_with(
        store: CredentialStore,
        upstream: Upstream,
        intercepted_cap: usize,
        tunnel_cap: usize,
        egress_policy: Option<Arc<EgressPolicy>>,
    ) -> io::Result<Self> {
        let providers = store.providers();
        if providers.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot start LLM broker without at least one configured provider",
            ));
        }
        let hosts: Vec<&str> = providers.iter().map(|p| p.api_host()).collect();
        let authority = tls::authority("Pithos LLM broker (this run only)", &hosts, &hosts)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let token = connect::random_token()?;
        // Leave `timeout_recv_body` unset so multi-minute SSE turns aren't cut
        // off by a total-body timer; header wait uses IDLE_TIMEOUT (300s).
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
            proxy_credentials: connect::proxy_credentials(&token),
            store,
            intercepted: providers.into_iter().collect(),
            intercepted_slots: Slots::new(intercepted_cap),
            tunnel_slots: Slots::new(tunnel_cap),
            tls: authority.server,
            agent,
            upstream,
            egress_policy,
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stopped);
        let max_workers = intercepted_cap.saturating_add(tunnel_cap);
        let acceptor = thread::Builder::new()
            .name("pithos-llm".into())
            .spawn(move || serve(listener, shared, server_stop, max_workers))?;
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
                if let Ok(worker) =
                    thread::Builder::new()
                        .name("pithos-llm-call".into())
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
    let Some((host, "443")) = target.rsplit_once(':') else {
        return http::respond(
            &mut socket,
            403,
            &[],
            b"pithos llm broker: only port 443 is allowed through this proxy\n",
        );
    };
    if let Some(provider) =
        ProviderId::from_api_host(host).filter(|provider| shared.intercepted.contains(provider))
    {
        let Some(_permit) = shared.intercepted_slots.try_acquire() else {
            return http::respond(
                &mut socket,
                503,
                &[],
                b"pithos llm broker: too many concurrent LLM requests\n",
            );
        };
        return connect::intercept_one(socket, Arc::clone(&shared.tls), |tls, head| {
            serve_request(tls, head, provider, shared)
        });
    }
    let tunnel_host = if let Some(policy) = &shared.egress_policy {
        match policy.check_connect(&target) {
            Ok(allowed_host) => allowed_host,
            Err(message) => return http::respond(&mut socket, 403, &[], message.as_bytes()),
        }
    } else {
        host.to_owned()
    };
    let Some(_permit) = shared.tunnel_slots.try_acquire() else {
        return http::respond(
            &mut socket,
            503,
            &[],
            b"pithos llm broker: too many concurrent HTTPS tunnels\n",
        );
    };
    if connect::tunnel(
        socket,
        &tunnel_host,
        shared.upstream.tunnel_override,
        true,
        ERROR_PREFIX,
        "pithos-llm-tunnel",
    )? == TunnelOutcome::NonPublicRefused
    {
        if let Some(policy) = &shared.egress_policy {
            policy.record_denial(&tunnel_host, "non-public IP");
        }
    }
    Ok(())
}

fn serve_request(
    tls: &mut BufReader<Tls>,
    head: &Head,
    provider: ProviderId,
    shared: &Shared,
) -> io::Result<()> {
    let framing = match head.body_framing() {
        Ok(framing) => framing,
        Err(reason) => return deny_json(tls, 400, "invalid_request", reason),
    };
    let route = match policy::route(
        provider,
        &head.method,
        &head.target,
        policy::is_websocket_upgrade(head),
    ) {
        Ok(route) => route,
        Err(reason) => return deny_json(tls, 403, "forbidden", &reason),
    };
    match route {
        LlmRoute::RejectWebsocket(_) => {
            let body = serde_json::json!({
                "error": {
                    "message": "pithos llm broker: WebSocket transport is not proxied; falling back to SSE",
                    "type": "upgrade_required",
                    "code": "pithos_websocket_unsupported",
                }
            });
            http::respond(
                tls.get_mut(),
                426,
                &[("Content-Type", "application/json; charset=utf-8")],
                body.to_string().as_bytes(),
            )
        }
        LlmRoute::Forward(provider) => {
            let credential =
                match refresh::ensure_fresh(&shared.store, provider, &shared.upstream.refresh) {
                    Ok(cred) => cred,
                    Err(error) => {
                        let message = error.user_message();
                        let body = serde_json::json!({
                            "message": message,
                            "error": {
                                "message": message,
                                "type": "authentication_error",
                                "code": "pithos_refresh_failed",
                            }
                        });
                        return http::respond(
                            tls.get_mut(),
                            401,
                            &[("Content-Type", "application/json; charset=utf-8")],
                            body.to_string().as_bytes(),
                        );
                    }
                };
            connect::send_continue(tls, head)?;
            let response = send_upstream(tls, head, framing, provider, &credential, shared);
            match response {
                Ok(response) => {
                    if response.status().as_u16() == 401 {
                        shared.store.mark_access_stale(provider, &credential.access);
                    }
                    http::relay_response(tls.get_mut(), &head.method, response, true)
                }
                Err(reason) => deny_json(tls, 502, "upstream_error", &reason),
            }
        }
    }
}

/// Headers dropped before forwarding upstream. Preserves `content-encoding`
/// (needed for Codex's zstd-compressed SSE bodies), `content-type`, `accept`,
/// `openai-beta`, `originator`, `session-id`, and `x-client-request-id`.
fn dropped_request_header(provider: ProviderId, name: &str) -> bool {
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
        || (provider == ProviderId::OpenAiCodex && name.eq_ignore_ascii_case("chatgpt-account-id"))
        // Pi sends its placeholder key here; the real one goes in `authorization`.
        || (provider == ProviderId::Anthropic && name.eq_ignore_ascii_case("x-api-key"))
}

fn send_upstream(
    tls: &mut BufReader<Tls>,
    head: &Head,
    framing: Framing,
    provider: ProviderId,
    credential: &OAuthCredential,
    shared: &Shared,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let base = shared.upstream.base_url(provider);
    let uri: ureq::http::Uri = format!("{base}{}", head.target)
        .parse()
        .map_err(|_| "malformed request target".to_string())?;
    let expected: ureq::http::Uri = base.parse().map_err(|_| "bad upstream".to_string())?;
    if !http::origin_form(&head.target)
        || uri.scheme() != expected.scheme()
        || uri.authority() != expected.authority()
    {
        return Err("malformed request target".into());
    }
    let mut request = ureq::http::Request::builder()
        .method(head.method.as_str())
        .uri(uri);
    for (name, value) in &head.headers {
        if !dropped_request_header(provider, name) {
            request = request.header(name.as_str(), value.as_slice());
        }
    }
    request = request.header("authorization", format!("Bearer {}", credential.access));
    if provider == ProviderId::OpenAiCodex {
        let Some(account_id) = credential.account_id.as_deref() else {
            return Err("openai-codex credential is missing accountId".into());
        };
        request = request.header("chatgpt-account-id", account_id);
    }
    let invalid = |_| "could not forward LLM request".to_string();
    let result = if framing == Framing::Length(0) {
        shared.agent.run(request.body(()).map_err(invalid)?)
    } else {
        let mut body = BodyReader::new(&mut *tls, framing);
        shared.agent.run(
            request
                .body(ureq::SendBody::from_reader(&mut body))
                .map_err(invalid)?,
        )
    };
    // ureq errors include the URL at most; credentials are only ever in headers.
    result.map_err(|error| format!("{provider} request failed: {error}"))
}

fn deny_json(tls: &mut BufReader<Tls>, status: u16, code: &str, reason: &str) -> io::Result<()> {
    let message = format!("{ERROR_PREFIX}: {reason}");
    let body = serde_json::json!({
        "message": message,
        "error": {
            "message": message,
            "code": code,
        }
    });
    http::respond(
        tls.get_mut(),
        status,
        &[("Content-Type", "application/json; charset=utf-8")],
        body.to_string().as_bytes(),
    )
}

#[cfg(test)]
mod tests;
