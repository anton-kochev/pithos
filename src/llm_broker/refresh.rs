//! Host-side OAuth token refresh for `openai`, `openai-codex`, and
//! `google-ai-ultra` (including RFC 9449 ES256 DPoP proof signing).
//!
//! Mirrors Pi 1.10.0's refresh flows in `@earendil-works/pi-ai` and
//! `@earendil-works/pi-coding-agent/dist/core/client-identity.js`. A Pi
//! upgrade that changes client IDs or token endpoints may require updating
//! these constants.

use super::store::{
    CredentialStore, DpopKey, GoogleClient, OAuthCredential, ProviderId, extract_codex_account_id,
    validate_dpop_key, validate_google_client,
};
use crate::https_broker::http;
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair},
};
use std::{
    io::Read,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const OPENAI_RESOURCE: &str = "https://api.openai.com/v1";
const OPENAI_DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
const OPENAI_EXPIRY_MARGIN_MS: i64 = 3 * 60 * 1000;

const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Refresh tokens with less than 5 minutes remaining (matches Pi's
/// `DEFAULT_OAUTH_MINIMUM_VALIDITY_MS`).
pub(crate) const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOKEN_RESPONSE_BYTES: u64 = 64 * 1024;

/// Token endpoint URLs. Tests point these at local fake servers.
#[derive(Clone)]
pub(crate) struct RefreshEndpoints {
    pub(crate) openai: String,
    pub(crate) openai_codex: String,
    pub(crate) google_ai_ultra: String,
    pub(crate) https_only: bool,
}

impl RefreshEndpoints {
    pub(crate) fn production() -> Self {
        Self {
            openai: OPENAI_TOKEN_URL.into(),
            openai_codex: CODEX_TOKEN_URL.into(),
            google_ai_ultra: GOOGLE_TOKEN_URL.into(),
            https_only: true,
        }
    }

    fn url(&self, provider: ProviderId) -> &str {
        match provider {
            ProviderId::OpenAi => &self.openai,
            ProviderId::OpenAiCodex => &self.openai_codex,
            ProviderId::GoogleAiUltra => &self.google_ai_ultra,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Remediation {
    ReLoginAndImport,
    ReImport,
}

/// Safe, actionable refresh failure. Never contains token values, client
/// secrets, or raw upstream response bodies.
#[derive(Debug, Clone)]
pub(crate) struct RefreshError {
    pub(crate) provider: ProviderId,
    pub(crate) reason: String,
    remediation: Remediation,
}

impl RefreshError {
    fn new(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self {
            provider,
            reason: reason.into(),
            remediation: Remediation::ReLoginAndImport,
        }
    }

    fn missing_google_client(reason: impl Into<String>) -> Self {
        Self {
            provider: ProviderId::GoogleAiUltra,
            reason: reason.into(),
            remediation: Remediation::ReImport,
        }
    }

    pub(crate) fn user_message(&self) -> String {
        match self.remediation {
            Remediation::ReLoginAndImport => format!(
                "pithos llm broker: {} token refresh failed ({}); run /login for {} inside Pi, then run `pithos auth import --from-project` on your Mac",
                self.provider, self.reason, self.provider
            ),
            Remediation::ReImport => format!(
                "pithos llm broker: {} token refresh failed ({}); re-run `pithos auth import` on your Mac",
                self.provider, self.reason
            ),
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn needs_refresh(cred: &OAuthCredential, now: i64) -> bool {
    now.saturating_add(REFRESH_MARGIN_MS) >= cred.expires
}

/// Return a valid credential for `provider`, refreshing on the host under
/// `auth.lock` (double-checked across concurrent runs) when within 5 minutes
/// of expiry.
pub(crate) fn ensure_fresh(
    store: &CredentialStore,
    provider: ProviderId,
    endpoints: &RefreshEndpoints,
) -> Result<OAuthCredential, RefreshError> {
    ensure_fresh_at(store, provider, endpoints, now_ms())
}

pub(crate) fn ensure_fresh_at(
    store: &CredentialStore,
    provider: ProviderId,
    endpoints: &RefreshEndpoints,
    now: i64,
) -> Result<OAuthCredential, RefreshError> {
    let stale_access = store.stale_access(provider);
    if let Some(cached) = store
        .cached(provider)
        .filter(|c| stale_access.as_deref() != Some(c.access.as_str()) && !needs_refresh(c, now))
    {
        return Ok(cached);
    }
    let agent = refresh_agent(endpoints.https_only);
    let mut refreshed = None;
    let outcome = store.with_lock(|map| {
        let Some(raw) = map.get(provider.as_str()).cloned() else {
            return Ok((
                Err(RefreshError::new(
                    provider,
                    "provider is no longer stored on the host",
                )),
                false,
            ));
        };
        let current: OAuthCredential = match serde_json::from_value(raw) {
            Ok(cred) => cred,
            Err(_) => {
                return Ok((
                    Err(RefreshError::new(
                        provider,
                        "stored credential is malformed",
                    )),
                    false,
                ));
            }
        };
        // Re-check under the cross-process lock: another parallel Pithos run
        // may have already rotated the refresh token and persisted a fresh one.
        let revoked = stale_access.as_deref() == Some(current.access.as_str());
        if !revoked && !needs_refresh(&current, now) {
            refreshed = Some(current.clone());
            return Ok((Ok(current), false));
        }
        match refresh_provider(&agent, provider, &current, endpoints, now) {
            Ok(next) => {
                let value = serde_json::to_value(&next)
                    .map_err(|_| std::io::Error::other("cannot serialize refreshed credential"))?;
                map.insert(provider.as_str().to_owned(), value);
                refreshed = Some(next.clone());
                Ok((Ok(next), true))
            }
            Err(error) => Ok((Err(error), false)),
        }
    });
    match outcome {
        Ok(Ok(cred)) => {
            if let Some(latest) = refreshed {
                store.update_cache(provider, latest);
            }
            Ok(cred)
        }
        Ok(Err(error)) => Err(error),
        Err(error) => Err(RefreshError::new(
            provider,
            format!("could not update host auth.json ({})", error.kind()),
        )),
    }
}

fn refresh_agent(https_only: bool) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .https_only(https_only)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(REFRESH_TIMEOUT))
            .build(),
    )
}

fn refresh_provider(
    agent: &ureq::Agent,
    provider: ProviderId,
    current: &OAuthCredential,
    endpoints: &RefreshEndpoints,
    now: i64,
) -> Result<OAuthCredential, RefreshError> {
    let url = endpoints.url(provider);
    match provider {
        ProviderId::OpenAi => refresh_openai(agent, url, current, now),
        ProviderId::OpenAiCodex => refresh_openai_codex(agent, url, current, now),
        ProviderId::GoogleAiUltra => refresh_google_ai_ultra(agent, url, current, now),
    }
}

struct TokenResponse {
    status: u16,
    json: Option<serde_json::Value>,
    dpop_nonce: Option<String>,
    server_time_secs: Option<i64>,
}

fn post_form(
    agent: &ureq::Agent,
    provider: ProviderId,
    url: &str,
    fields: &[(&str, &str)],
    dpop: Option<&str>,
) -> Result<TokenResponse, RefreshError> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields {
        serializer.append_pair(key, value);
    }
    let body = serializer.finish().into_bytes();
    let mut builder = ureq::http::Request::builder()
        .method("POST")
        .uri(url)
        .header("accept", "application/json")
        .header("content-type", "application/x-www-form-urlencoded");
    if let Some(proof) = dpop {
        builder = builder.header("dpop", proof);
    }
    let request = builder
        .body(body)
        .map_err(|_| RefreshError::new(provider, "invalid token endpoint URL"))?;
    let response = agent
        .run(request)
        .map_err(|error| RefreshError::new(provider, format!("token endpoint error: {error}")))?;
    let (parts, body) = response.into_parts();
    let status = parts.status.as_u16();
    let dpop_nonce = parts
        .headers
        .get("dpop-nonce")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let server_time_secs = parts
        .headers
        .get("date")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date_secs);
    let mut bytes = Vec::new();
    let _ = body
        .into_reader()
        .take(MAX_TOKEN_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes);
    let json = if bytes.len() as u64 <= MAX_TOKEN_RESPONSE_BYTES {
        serde_json::from_slice(&bytes).ok()
    } else {
        None
    };
    Ok(TokenResponse {
        status,
        json,
        dpop_nonce,
        server_time_secs,
    })
}

/// Extract only a short safe OAuth error code (`error` string) from a token
/// response, never arbitrary body text.
fn safe_oauth_error(status: u16, json: Option<&serde_json::Value>) -> String {
    let code = json
        .and_then(|v| v.get("error"))
        .and_then(|e| e.as_str())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
    match code {
        Some(code) => format!("HTTP {status}, {code}"),
        None => format!("HTTP {status}"),
    }
}

fn require_string(
    json: &serde_json::Value,
    field: &str,
    provider: ProviderId,
) -> Result<String, RefreshError> {
    json.get(field)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| RefreshError::new(provider, format!("token response missing {field}")))
}

fn require_positive_secs(
    json: &serde_json::Value,
    field: &str,
    provider: ProviderId,
) -> Result<i64, RefreshError> {
    let value = json.get(field).and_then(|v| {
        v.as_i64().or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0 && *f <= i64::MAX as f64)
                .map(|f| f as i64)
        })
    });
    match value {
        Some(secs) if secs > 0 => Ok(secs),
        _ => Err(RefreshError::new(
            provider,
            format!("token response has invalid {field}"),
        )),
    }
}

fn refresh_openai(
    agent: &ureq::Agent,
    url: &str,
    current: &OAuthCredential,
    now: i64,
) -> Result<OAuthCredential, RefreshError> {
    let Some(client_id) = current
        .client_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    else {
        return Err(RefreshError::new(
            ProviderId::OpenAi,
            "stored credential has no clientId",
        ));
    };
    let response = post_form(
        agent,
        ProviderId::OpenAi,
        url,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", &current.refresh),
            ("resource", OPENAI_RESOURCE),
        ],
        None,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(RefreshError::new(
            ProviderId::OpenAi,
            safe_oauth_error(response.status, response.json.as_ref()),
        ));
    }
    let Some(json) = response.json.as_ref().filter(|v| v.is_object()) else {
        return Err(RefreshError::new(
            ProviderId::OpenAi,
            "token response was not JSON",
        ));
    };
    let access = require_string(json, "access_token", ProviderId::OpenAi)?;
    let refresh = require_string(json, "refresh_token", ProviderId::OpenAi)?;
    let scope = require_string(json, "scope", ProviderId::OpenAi)?;
    let expires_in = require_positive_secs(json, "expires_in", ProviderId::OpenAi)?;
    let scopes: Vec<String> = scope.split_whitespace().map(str::to_owned).collect();
    if !scopes.iter().any(|s| s == OPENAI_DIRECT_SCOPE) {
        return Err(RefreshError::new(
            ProviderId::OpenAi,
            format!("grant missing {OPENAI_DIRECT_SCOPE} scope"),
        ));
    }
    let mut updated = current.clone();
    updated.access = access;
    updated.refresh = refresh;
    updated.expires = now
        .saturating_add(expires_in.saturating_mul(1000))
        .saturating_sub(OPENAI_EXPIRY_MARGIN_MS);
    updated.client_id = Some(client_id.to_owned());
    updated.scopes = Some(scopes);
    Ok(updated)
}

fn refresh_openai_codex(
    agent: &ureq::Agent,
    url: &str,
    current: &OAuthCredential,
    now: i64,
) -> Result<OAuthCredential, RefreshError> {
    let response = post_form(
        agent,
        ProviderId::OpenAiCodex,
        url,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &current.refresh),
            ("client_id", CODEX_CLIENT_ID),
        ],
        None,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(RefreshError::new(
            ProviderId::OpenAiCodex,
            safe_oauth_error(response.status, response.json.as_ref()),
        ));
    }
    let Some(json) = response.json.as_ref().filter(|v| v.is_object()) else {
        return Err(RefreshError::new(
            ProviderId::OpenAiCodex,
            "token response was not JSON",
        ));
    };
    let access = require_string(json, "access_token", ProviderId::OpenAiCodex)?;
    let refresh = require_string(json, "refresh_token", ProviderId::OpenAiCodex)?;
    let expires_in = require_positive_secs(json, "expires_in", ProviderId::OpenAiCodex)?;
    let account_id = extract_codex_account_id(&access).ok_or_else(|| {
        RefreshError::new(
            ProviderId::OpenAiCodex,
            "could not extract accountId from refreshed token",
        )
    })?;
    let mut updated = current.clone();
    updated.access = access;
    updated.refresh = refresh;
    updated.expires = now.saturating_add(expires_in.saturating_mul(1000));
    updated.account_id = Some(account_id);
    Ok(updated)
}

fn refresh_google_ai_ultra(
    agent: &ureq::Agent,
    url: &str,
    current: &OAuthCredential,
    now: i64,
) -> Result<OAuthCredential, RefreshError> {
    let Some(client) = current.client.as_ref() else {
        return Err(RefreshError::missing_google_client(
            "stored credential has no Google OAuth client config",
        ));
    };
    validate_google_client(client).map_err(RefreshError::missing_google_client)?;
    let Some(dpop_key) = current.dpop_key.as_ref() else {
        return Err(RefreshError::new(
            ProviderId::GoogleAiUltra,
            "stored credential has no dpopKey",
        ));
    };
    validate_dpop_key(dpop_key)
        .map_err(|reason| RefreshError::new(ProviderId::GoogleAiUltra, reason))?;

    let mut nonce = current.dpop_nonce.clone();
    let mut iat_override: Option<i64> = None;
    let mut response = send_google_refresh(
        agent,
        url,
        client,
        &current.refresh,
        dpop_key,
        nonce.as_deref(),
        iat_override,
        now,
    )?;

    // Mirror Pi's google-ai-ultra.js: retry up to twice for a fresh DPoP-Nonce
    // (`use_dpop_nonce`) and/or clock skew (`invalid_dpop_proof` using `Date`).
    for _ in 0..2 {
        let error_code = response
            .json
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(|e| e.as_str());
        match (
            error_code,
            response.dpop_nonce.as_deref(),
            iat_override,
            response.server_time_secs,
        ) {
            (Some("use_dpop_nonce"), Some(fresh_nonce), _, _)
                if nonce.as_deref() != Some(fresh_nonce) =>
            {
                nonce = Some(fresh_nonce.to_owned());
            }
            (Some("invalid_dpop_proof"), _, None, Some(server_time)) => {
                iat_override = Some(server_time);
            }
            _ => break,
        }
        response = send_google_refresh(
            agent,
            url,
            client,
            &current.refresh,
            dpop_key,
            nonce.as_deref(),
            iat_override,
            now,
        )?;
    }

    if response.status != 200 {
        return Err(RefreshError::new(
            ProviderId::GoogleAiUltra,
            safe_oauth_error(response.status, response.json.as_ref()),
        ));
    }
    let Some(json) = response.json.as_ref().filter(|v| v.is_object()) else {
        return Err(RefreshError::new(
            ProviderId::GoogleAiUltra,
            "token response was not JSON",
        ));
    };
    let access = require_string(json, "access_token", ProviderId::GoogleAiUltra)?;
    let expires_in = json
        .get("expires_in")
        .and_then(|v| {
            v.as_i64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f > 0.0 && *f <= i64::MAX as f64)
                    .map(|f| f as i64)
            })
        })
        .unwrap_or(3599);
    let mut updated = current.clone();
    updated.access = access;
    updated.expires = now.saturating_add(expires_in.saturating_mul(1000));
    updated.dpop_nonce = response.dpop_nonce.or(nonce);
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
fn send_google_refresh(
    agent: &ureq::Agent,
    url: &str,
    client: &GoogleClient,
    refresh_token: &str,
    dpop_key: &DpopKey,
    nonce: Option<&str>,
    iat_override: Option<i64>,
    now_ms: i64,
) -> Result<TokenResponse, RefreshError> {
    let mut jti_bytes = [0_u8; 24];
    getrandom::fill(&mut jti_bytes)
        .map_err(|_| RefreshError::new(ProviderId::GoogleAiUltra, "randomness unavailable"))?;
    let jti = http::base64url(&jti_bytes);
    let iat = iat_override.unwrap_or(now_ms / 1000);
    let proof = create_dpop_proof(dpop_key, url, &jti, iat, nonce)
        .map_err(|reason| RefreshError::new(ProviderId::GoogleAiUltra, reason))?;
    post_form(
        agent,
        ProviderId::GoogleAiUltra,
        url,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &client.id),
            ("client_secret", &client.secret),
        ],
        Some(&proof),
    )
}

/// Sign an RFC 9449 DPoP proof JWT (ES256, raw 64-byte `R||S` signature) using
/// the P-256 JWK stored in `dpopKey`.
pub(crate) fn create_dpop_proof(
    key: &DpopKey,
    token_url: &str,
    jti: &str,
    iat: i64,
    nonce: Option<&str>,
) -> Result<String, String> {
    validate_dpop_key(key)?;
    let x = http::decode_base64_any(&key.x).ok_or("malformed dpopKey.x")?;
    let y = http::decode_base64_any(&key.y).ok_or("malformed dpopKey.y")?;
    let d = http::decode_base64_any(&key.d).ok_or("malformed dpopKey.d")?;
    let mut public_key = Vec::with_capacity(65);
    public_key.push(0x04);
    public_key.extend_from_slice(&x);
    public_key.extend_from_slice(&y);

    let rng = SystemRandom::new();
    let pair = EcdsaKeyPair::from_private_key_and_public_key(
        &ECDSA_P256_SHA256_FIXED_SIGNING,
        &d,
        &public_key,
        &rng,
    )
    .map_err(|_| "cannot load Google AI Ultra DPoP signing key".to_string())?;

    let header = serde_json::json!({
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk": {
            "kty": key.kty,
            "crv": key.crv,
            "x": key.x,
            "y": key.y,
        }
    });
    let mut payload = serde_json::Map::new();
    payload.insert("jti".into(), serde_json::Value::String(jti.to_owned()));
    if let Some(nonce) = nonce {
        payload.insert("nonce".into(), serde_json::Value::String(nonce.to_owned()));
    }
    payload.insert("htm".into(), serde_json::Value::String("POST".into()));
    payload.insert(
        "htu".into(),
        serde_json::Value::String(token_url.to_owned()),
    );
    payload.insert("iat".into(), serde_json::Value::Number(iat.into()));

    let header_b64 = http::base64url(header.to_string().as_bytes());
    let payload_b64 = http::base64url(serde_json::Value::Object(payload).to_string().as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    let signature = pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| "cannot sign Google AI Ultra DPoP proof".to_string())?;
    Ok(format!(
        "{signing_input}.{}",
        http::base64url(signature.as_ref())
    ))
}

/// Parse an HTTP `Date` header (RFC 7231 IMF-fixdate, e.g.
/// `Sat, 19 Dec 2026 01:02:03 GMT`) into Unix seconds.
pub(crate) fn parse_http_date_secs(header: &str) -> Option<i64> {
    let mut parts = header.split_whitespace();
    let _weekday = parts.next()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let month: i64 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut hms = time.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let second: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1..=31).contains(&day)
        || !(1970..=9999).contains(&year)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    // Howard Hinnant's civil-to-days algorithm (UTC, Gregorian).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_broker::store::{
        AUTH_FILE,
        tests::{fake_codex_jwt, test_dpop_key, test_google_client},
    };
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    use std::{
        collections::BTreeMap,
        fs,
        io::BufReader,
        net::TcpListener,
        os::unix::fs::PermissionsExt,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    #[test]
    fn dpop_proof_verifies_as_raw_es256_and_omits_private_key() {
        let key = test_dpop_key();
        let proof = create_dpop_proof(
            &key,
            GOOGLE_TOKEN_URL,
            "jti-123",
            1_700_000_000,
            Some("nonce-abc"),
        )
        .unwrap();
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&http::decode_base64_any(parts[0]).unwrap()).unwrap();
        assert_eq!(header["typ"], "dpop+jwt");
        assert_eq!(header["alg"], "ES256");
        assert!(
            header["jwk"].get("d").is_none(),
            "must never leak private d"
        );
        assert_eq!(header["jwk"]["x"], key.x);
        assert_eq!(header["jwk"]["y"], key.y);

        let payload: serde_json::Value =
            serde_json::from_slice(&http::decode_base64_any(parts[1]).unwrap()).unwrap();
        assert_eq!(payload["htm"], "POST");
        assert_eq!(payload["htu"], GOOGLE_TOKEN_URL);
        assert_eq!(payload["jti"], "jti-123");
        assert_eq!(payload["iat"], 1_700_000_000);
        assert_eq!(payload["nonce"], "nonce-abc");

        let sig = http::decode_base64_any(parts[2]).unwrap();
        assert_eq!(sig.len(), 64, "Google requires raw R||S 64-byte signature");

        let mut public_key = vec![0x04];
        public_key.extend_from_slice(&http::decode_base64_any(&key.x).unwrap());
        public_key.extend_from_slice(&http::decode_base64_any(&key.y).unwrap());
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public_key)
            .verify(signing_input.as_bytes(), &sig)
            .unwrap();
    }

    #[test]
    fn http_date_parser_matches_known_timestamps() {
        assert_eq!(
            parse_http_date_secs("Thu, 01 Jan 1970 00:00:00 GMT"),
            Some(0)
        );
        assert_eq!(
            parse_http_date_secs("Sun, 09 Sep 2001 01:46:40 GMT"),
            Some(1_000_000_000)
        );
        assert_eq!(
            parse_http_date_secs("Fri, 29 Feb 2024 12:34:56 GMT"),
            Some(1_709_210_096)
        );
        assert_eq!(parse_http_date_secs("not a date"), None);
    }

    fn spawn_token_server(
        handler: impl Fn(usize, http::Head, String) -> (u16, Vec<(String, String)>, String)
        + Send
        + Sync
        + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let handler = Arc::clone(&handler);
                thread::spawn(move || {
                    let mut reader = BufReader::new(socket);
                    let Ok(Some(head)) = http::read_head(&mut reader) else {
                        return;
                    };
                    let framing = head.body_framing().unwrap();
                    let body =
                        http::read_body(&mut http::BodyReader::new(&mut reader, framing), 65536)
                            .unwrap();
                    let (status, headers, resp_body) =
                        handler(n, head, String::from_utf8_lossy(&body).into_owned());
                    let header_refs: Vec<(&str, &str)> = headers
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    let _ =
                        http::respond(reader.get_mut(), status, &header_refs, resp_body.as_bytes());
                });
            }
        });
        (url, calls)
    }

    fn temp_store(initial_json: serde_json::Value) -> (tempfile::TempDir, CredentialStore) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let auth_path = dir.path().join(AUTH_FILE);
        fs::write(
            &auth_path,
            serde_json::to_vec_pretty(&initial_json).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600)).unwrap();
        let initial =
            crate::llm_broker::store::parse_auth_json(&fs::read(&auth_path).unwrap()).unwrap();
        (dir, CredentialStore::new(auth_path, initial))
    }

    #[test]
    fn google_refresh_retries_nonce_and_clock_skew_and_persists_nonce() {
        let (url, calls) = spawn_token_server(|n, head, body| {
            assert!(body.contains("grant_type=refresh_token"));
            assert!(body.contains("refresh_token=g-refresh"));
            assert!(body.contains("client_id=test-google-client-id"));
            assert!(body.contains("client_secret=test-google-client-secret"));
            let dpop = std::str::from_utf8(head.header("dpop").unwrap()).unwrap();
            let payload_b64 = dpop.split('.').nth(1).unwrap();
            let payload: serde_json::Value =
                serde_json::from_slice(&http::decode_base64_any(payload_b64).unwrap()).unwrap();
            match n {
                0 => (
                    400,
                    vec![("DPoP-Nonce".into(), "server-nonce-1".into())],
                    r#"{"error":"use_dpop_nonce"}"#.into(),
                ),
                1 => {
                    assert_eq!(payload["nonce"], "server-nonce-1");
                    (
                        400,
                        vec![("Date".into(), "Sun, 09 Sep 2001 01:46:40 GMT".into())],
                        r#"{"error":"invalid_dpop_proof"}"#.into(),
                    )
                }
                _ => {
                    assert_eq!(payload["nonce"], "server-nonce-1");
                    assert_eq!(payload["iat"], 1_000_000_000);
                    (
                        200,
                        vec![("DPoP-Nonce".into(), "server-nonce-2".into())],
                        r#"{"access_token":"g-new-access","expires_in":3600}"#.into(),
                    )
                }
            }
        });
        let (_dir, store) = temp_store(serde_json::json!({
            "google-ai-ultra": {
                "type": "oauth",
                "access": "g-old-access",
                "refresh": "g-refresh",
                "expires": 1_000_000,
                "dpopKey": test_dpop_key(),
                "client": test_google_client(),
            }
        }));
        let endpoints = RefreshEndpoints {
            openai: url.clone(),
            openai_codex: url.clone(),
            google_ai_ultra: url,
            https_only: false,
        };
        let cred =
            ensure_fresh_at(&store, ProviderId::GoogleAiUltra, &endpoints, 2_000_000).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(cred.access, "g-new-access");
        assert_eq!(cred.dpop_nonce.as_deref(), Some("server-nonce-2"));
    }

    #[test]
    fn google_refresh_without_client_returns_clear_reimport_error() {
        let (_dir, store) = temp_store(serde_json::json!({
            "google-ai-ultra": {
                "type": "oauth",
                "access": "g-old-access",
                "refresh": "g-refresh-secret",
                "expires": 1_000_000,
                "dpopKey": test_dpop_key(),
            }
        }));
        let endpoints = RefreshEndpoints {
            openai: "http://127.0.0.1:1/unused".into(),
            openai_codex: "http://127.0.0.1:1/unused".into(),
            google_ai_ultra: "http://127.0.0.1:1/unused".into(),
            https_only: false,
        };
        let err =
            ensure_fresh_at(&store, ProviderId::GoogleAiUltra, &endpoints, 2_000_000).unwrap_err();
        let msg = err.user_message();
        assert!(msg.contains("google-ai-ultra"), "{msg}");
        assert!(msg.contains("pithos auth import"), "{msg}");
        assert!(!msg.contains("g-refresh-secret"), "{msg}");
    }

    #[test]
    fn openai_and_codex_refreshes_rotate_tokens_and_double_checked_lock_reuses_disk() {
        let new_codex_jwt = fake_codex_jwt("acct-rotated");
        let jwt_for_server = new_codex_jwt.clone();
        let (url, calls) = spawn_token_server(move |_n, _head, body| {
            if body.contains("client_id=cid-openai") {
                (
                    200,
                    vec![],
                    serde_json::json!({
                        "access_token": "oa-new",
                        "refresh_token": "oa-refresh-2",
                        "scope": "openid chatgpt.tokens.use.direct",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    vec![],
                    serde_json::json!({
                        "access_token": jwt_for_server,
                        "refresh_token": "codex-refresh-2",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            }
        });
        let (dir, store) = temp_store(serde_json::json!({
            "openai": {
                "type": "oauth",
                "access": "oa-old",
                "refresh": "oa-refresh-1",
                "expires": 1_000_000,
                "clientId": "cid-openai",
            },
            "openai-codex": {
                "type": "oauth",
                "access": fake_codex_jwt("acct-old"),
                "refresh": "codex-refresh-1",
                "expires": 1_000_000,
                "accountId": "acct-old",
            }
        }));
        let endpoints = RefreshEndpoints {
            openai: url.clone(),
            openai_codex: url.clone(),
            google_ai_ultra: url,
            https_only: false,
        };
        let oa = ensure_fresh_at(&store, ProviderId::OpenAi, &endpoints, 2_000_000).unwrap();
        assert_eq!(oa.access, "oa-new");
        assert_eq!(oa.refresh, "oa-refresh-2");
        let codex =
            ensure_fresh_at(&store, ProviderId::OpenAiCodex, &endpoints, 2_000_000).unwrap();
        assert_eq!(codex.access, new_codex_jwt);
        assert_eq!(codex.account_id.as_deref(), Some("acct-rotated"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Simulate a second process with stale in-memory cache reading the same
        // auth.json: double-checked lock must reuse disk without calling server.
        let stale_store = CredentialStore::new(
            dir.path().join(AUTH_FILE),
            BTreeMap::from([(
                ProviderId::OpenAi,
                OAuthCredential {
                    kind: "oauth".into(),
                    access: "oa-old".into(),
                    refresh: "oa-refresh-1".into(),
                    expires: 1_000_000,
                    client_id: Some("cid-openai".into()),
                    scopes: None,
                    account_id: None,
                    dpop_key: None,
                    dpop_nonce: None,
                    client: None,
                    extra: BTreeMap::new(),
                },
            )]),
        );
        let reused =
            ensure_fresh_at(&stale_store, ProviderId::OpenAi, &endpoints, 2_000_000).unwrap();
        assert_eq!(reused.access, "oa-new");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn refresh_failure_names_provider_and_relogin_steps_without_echoing_tokens() {
        let (url, _) = spawn_token_server(|_, _, _| {
            (
                401,
                vec![],
                r#"{"error":"invalid_grant","error_description":"SECRET_LEAK_CANARY"}"#.into(),
            )
        });
        let (_dir, store) = temp_store(serde_json::json!({
            "openai": {
                "type": "oauth",
                "access": "oa-old-secret",
                "refresh": "oa-refresh-secret",
                "expires": 1_000_000,
                "clientId": "cid-openai",
            }
        }));
        let endpoints = RefreshEndpoints {
            openai: url.clone(),
            openai_codex: url.clone(),
            google_ai_ultra: url,
            https_only: false,
        };
        let err = ensure_fresh_at(&store, ProviderId::OpenAi, &endpoints, 2_000_000).unwrap_err();
        let msg = err.user_message();
        assert!(msg.contains("openai"), "{msg}");
        assert!(msg.contains("invalid_grant"), "{msg}");
        assert!(msg.contains("/login"), "{msg}");
        assert!(msg.contains("pithos auth import --from-project"), "{msg}");
        assert!(!msg.contains("SECRET_LEAK_CANARY"), "{msg}");
        assert!(!msg.contains("oa-old-secret"), "{msg}");
        assert!(!msg.contains("oa-refresh-secret"), "{msg}");
    }
}
