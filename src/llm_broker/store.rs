//! Host-owned LLM credential store (`~/.config/pithos/llm/auth.json`),
//! cross-process `flock` serialization, and container placeholder synthesis.
//!
//! Real token values and DPoP private keys are never logged or included in
//! `Debug` output or error messages.

use crate::https_broker::http;
use fs2::FileExt;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(crate) const AUTH_FILE: &str = "auth.json";
pub(crate) const LOCK_FILE: &str = "auth.lock";
pub(crate) const MAX_AUTH_BYTES: u64 = 128 * 1024;
/// Year 2100-01-01T00:00:00Z in Unix milliseconds: finite JS integer far enough
/// in the future that Pi in the container never attempts an OAuth refresh.
pub(crate) const DUMMY_EXPIRES_MS: i64 = 4_102_444_800_000;
pub(crate) const PLACEHOLDER_PREFIX: &str = "pithos-broker";
const API_KEY_KIND: &str = "api_key";
const CODEX_JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";

/// Providers managed by the LLM broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderId {
    OpenAi,
    OpenAiCodex,
    GoogleAiUltra,
    /// API keys only; Claude Pro/Max OAuth logins are not brokered.
    Anthropic,
}

impl ProviderId {
    pub const ALL: [Self; 4] = [
        Self::OpenAi,
        Self::OpenAiCodex,
        Self::GoogleAiUltra,
        Self::Anthropic,
    ];

    /// Comma-separated provider names for usage and error messages.
    pub fn names() -> String {
        Self::ALL.map(Self::as_str).join(", ")
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCodex => "openai-codex",
            Self::GoogleAiUltra => "google-ai-ultra",
            Self::Anthropic => "anthropic",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "openai" => Some(Self::OpenAi),
            "openai-codex" => Some(Self::OpenAiCodex),
            "google-ai-ultra" => Some(Self::GoogleAiUltra),
            "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub(crate) fn api_host(self) -> &'static str {
        match self {
            Self::OpenAi => "api.openai.com",
            Self::OpenAiCodex => "chatgpt.com",
            Self::GoogleAiUltra => "generativelanguage.googleapis.com",
            Self::Anthropic => "api.anthropic.com",
        }
    }

    /// OAuth token/device host contacted from inside the container during
    /// `/login` (verified against Pi 1.10.0's OAuth modules). API-key logins
    /// contact no host.
    pub(crate) fn login_host(self) -> Option<&'static str> {
        match self {
            Self::OpenAi | Self::OpenAiCodex => Some("auth.openai.com"),
            Self::GoogleAiUltra => Some("oauth2.googleapis.com"),
            Self::Anthropic => None,
        }
    }

    pub(crate) fn from_api_host(host: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.api_host().eq_ignore_ascii_case(host))
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// P-256 JWK bound to a Google AI Ultra refresh token (RFC 9449 DPoP).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DpopKey {
    pub(crate) kty: String,
    pub(crate) crv: String,
    pub(crate) x: String,
    pub(crate) y: String,
    pub(crate) d: String,
}

impl fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DpopKey")
            .field("kty", &self.kty)
            .field("crv", &self.crv)
            .field("d", &"[redacted]")
            .finish()
    }
}

/// Public Desktop OAuth client identity for Google AI Ultra, extracted from
/// Pi's `client-identity.js` inside the trusted base image during
/// `pithos auth import` and stored on the host only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleClient {
    pub id: String,
    pub secret: String,
}

impl fmt::Debug for GoogleClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleClient")
            .field("id", &self.id)
            .field("secret", &"[redacted]")
            .finish()
    }
}

/// One provider entry in `auth.json`, matching Pi 1.10.0's OAuth schema.
///
/// API keys (`anthropic`) reuse this shape in memory: `kind` is `api_key`,
/// `access` holds the key, `refresh` is empty, and `expires` never elapses. Go
/// through [`credential_from_value`] and [`credential_to_value`] so the file
/// keeps Pi's `{"type":"api_key","key":"..."}` form.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OAuthCredential {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) access: String,
    pub(crate) refresh: String,
    #[serde(deserialize_with = "deserialize_expires_ms")]
    pub(crate) expires: i64,
    #[serde(rename = "clientId", default, skip_serializing_if = "Option::is_none")]
    pub(crate) client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scopes: Option<Vec<String>>,
    #[serde(rename = "accountId", default, skip_serializing_if = "Option::is_none")]
    pub(crate) account_id: Option<String>,
    #[serde(rename = "dpopKey", default, skip_serializing_if = "Option::is_none")]
    pub(crate) dpop_key: Option<DpopKey>,
    #[serde(rename = "dpopNonce", default, skip_serializing_if = "Option::is_none")]
    pub(crate) dpop_nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) client: Option<GoogleClient>,
    #[serde(flatten)]
    pub(crate) extra: BTreeMap<String, serde_json::Value>,
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthCredential")
            .field("kind", &self.kind)
            .field("access", &"[redacted]")
            .field("refresh", &"[redacted]")
            .field("expires", &self.expires)
            .field("has_client_id", &self.client_id.is_some())
            .field("has_account_id", &self.account_id.is_some())
            .field("has_dpop_key", &self.dpop_key.is_some())
            .field("has_dpop_nonce", &self.dpop_nonce.is_some())
            .field("has_client", &self.client.is_some())
            .finish()
    }
}

/// Read one `auth.json` entry. Never includes secret values in errors.
pub(crate) fn credential_from_value(
    provider: ProviderId,
    value: serde_json::Value,
) -> Result<OAuthCredential, String> {
    if provider != ProviderId::Anthropic {
        return serde_json::from_value(value)
            .map_err(|_| format!("{provider}: malformed OAuth credential"));
    }
    let field = |name: &str| value.get(name).and_then(|v| v.as_str());
    let (Some(API_KEY_KIND), Some(key)) = (field("type"), field("key")) else {
        return Err(format!(
            "{provider}: expected an API key entry; only API keys are supported"
        ));
    };
    Ok(OAuthCredential {
        kind: API_KEY_KIND.into(),
        access: key.into(),
        refresh: String::new(),
        expires: i64::MAX,
        client_id: None,
        scopes: None,
        account_id: None,
        dpop_key: None,
        dpop_nonce: None,
        client: None,
        extra: BTreeMap::new(),
    })
}

/// Inverse of [`credential_from_value`].
pub(crate) fn credential_to_value(cred: &OAuthCredential) -> io::Result<serde_json::Value> {
    if cred.kind == API_KEY_KIND {
        return Ok(serde_json::json!({ "type": API_KEY_KIND, "key": cred.access }));
    }
    serde_json::to_value(cred).map_err(|_| io::Error::other("cannot serialize credential"))
}

fn deserialize_expires_ms<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if let Some(i) = value.as_i64() {
        return Ok(i);
    }
    if let Some(f) = value
        .as_f64()
        .filter(|f| f.is_finite() && *f >= i64::MIN as f64 && *f <= i64::MAX as f64)
    {
        return Ok(f as i64);
    }
    Err(serde::de::Error::custom(
        "expires must be a finite Unix millisecond timestamp",
    ))
}

/// Extract `chatgpt_account_id` from an OpenAI Codex access-token JWT,
/// matching Pi's `extractAccountId` in `openai-codex-responses.js`.
pub(crate) fn extract_codex_account_id(access_token: &str) -> Option<String> {
    let mut parts = access_token.split('.');
    let (_header, payload, _sig, None) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next())
    else {
        return None;
    };
    let decoded = http::decode_base64_any(payload)?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let account_id = json
        .get(CODEX_JWT_CLAIM_PATH)?
        .get("chatgpt_account_id")?
        .as_str()?;
    (!account_id.is_empty()).then(|| account_id.to_owned())
}

/// Synthesize the dummy 3-part JWT used for `openai-codex` inside the
/// container. Pi's `openai-codex-responses.js` decodes segment 2 with standard
/// `atob()` before sending any request, so we use standard base64 (`+`/`/`/`=`,
/// no `-`/`_`).
pub(crate) fn dummy_codex_access() -> String {
    let payload = serde_json::json!({
        CODEX_JWT_CLAIM_PATH: { "chatgpt_account_id": PLACEHOLDER_PREFIX }
    })
    .to_string();
    format!(
        "eyJhbGciOiJub25lIn0.{}.pithos",
        http::base64(payload.as_bytes())
    )
}

/// True when a credential is a Pithos broker placeholder rather than a real
/// provider login.
pub(crate) fn is_placeholder(cred: &OAuthCredential) -> bool {
    cred.refresh == PLACEHOLDER_PREFIX
        || cred.access.starts_with(PLACEHOLDER_PREFIX)
        || cred.account_id.as_deref() == Some(PLACEHOLDER_PREFIX)
        || cred.access == dummy_codex_access()
}

/// Check that a stored OAuth credential has the required shape for `provider`.
/// Never includes secret values in error messages.
pub(crate) fn validate_credential(
    provider: ProviderId,
    cred: &OAuthCredential,
) -> Result<(), String> {
    if provider == ProviderId::Anthropic {
        return validate_anthropic_key(&cred.access);
    }
    if cred.kind != "oauth" {
        return Err(format!("{provider}: expected type \"oauth\""));
    }
    if cred.access.trim().is_empty() || cred.refresh.trim().is_empty() {
        return Err(format!("{provider}: missing access or refresh token"));
    }
    if is_placeholder(cred) {
        return Err(format!(
            "{provider}: entry is a Pithos placeholder, not a real login"
        ));
    }
    match provider {
        ProviderId::OpenAi => {
            if cred
                .client_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            {
                return Err("openai: missing clientId".into());
            }
        }
        ProviderId::OpenAiCodex => {
            let has_account = cred
                .account_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
                || extract_codex_account_id(&cred.access).is_some();
            if !has_account {
                return Err("openai-codex: missing accountId".into());
            }
        }
        ProviderId::GoogleAiUltra => {
            let Some(key) = &cred.dpop_key else {
                return Err("google-ai-ultra: missing dpopKey".into());
            };
            validate_dpop_key(key)?;
            if let Some(client) = &cred.client {
                validate_google_client(client)?;
            }
        }
        ProviderId::Anthropic => {}
    }
    Ok(())
}

/// Key prefixes vary by key type, so refuse only what is known not to work.
fn validate_anthropic_key(key: &str) -> Result<(), String> {
    let reason = if key.starts_with(PLACEHOLDER_PREFIX) {
        "entry is a Pithos placeholder, not a real key"
    } else if key.starts_with('!') || key.contains('$') {
        "key is a command or environment reference; store the literal API key"
    } else if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        "malformed API key"
    } else if key.starts_with("sk-ant-oat") {
        "only API keys are supported, not OAuth tokens"
    } else if key.starts_with("sk-ant-admin") {
        "Admin API keys cannot call models; use a regular API key"
    } else {
        return Ok(());
    };
    Err(format!("anthropic: {reason}"))
}

pub(crate) fn validate_google_client(client: &GoogleClient) -> Result<(), String> {
    let valid_token = |value: &str| {
        !value.is_empty()
            && value.len() <= 512
            && value
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'\'' | b'"' | b'`'))
    };
    if !valid_token(&client.id) || !valid_token(&client.secret) {
        return Err("google-ai-ultra: malformed client id or secret".into());
    }
    Ok(())
}

pub(crate) fn validate_dpop_key(key: &DpopKey) -> Result<(), String> {
    if key.kty != "EC" || key.crv != "P-256" {
        return Err("google-ai-ultra: dpopKey must be an EC P-256 JWK".into());
    }
    for (field, value) in [("x", &key.x), ("y", &key.y), ("d", &key.d)] {
        let Some(bytes) = http::decode_base64_any(value) else {
            return Err(format!("google-ai-ultra: malformed dpopKey.{field}"));
        };
        if bytes.len() != 32 {
            return Err(format!(
                "google-ai-ultra: dpopKey.{field} must be 32 bytes for P-256"
            ));
        }
    }
    Ok(())
}

/// Parse supported providers from an `auth.json` byte slice. Unknown providers
/// are skipped; malformed supported entries return a safe error with no token
/// values.
pub(crate) fn parse_auth_json(
    bytes: &[u8],
) -> Result<BTreeMap<ProviderId, OAuthCredential>, String> {
    let raw: BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(bytes).map_err(|_| "auth.json must be a JSON object".to_string())?;
    let mut parsed = BTreeMap::new();
    for (key, value) in raw {
        let Some(provider) = ProviderId::parse(&key) else {
            continue;
        };
        let mut cred = credential_from_value(provider, value)?;
        validate_credential(provider, &cred)?;
        if provider == ProviderId::OpenAiCodex
            && cred
                .account_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
        {
            cred.account_id = extract_codex_account_id(&cred.access);
        }
        parsed.insert(provider, cred);
    }
    Ok(parsed)
}

/// Build the synthetic placeholder `auth.json` mounted read-only into the
/// container for `providers`. Contains zero real tokens or DPoP keys.
pub(crate) fn dummy_auth_json(providers: &[ProviderId]) -> String {
    let mut map = serde_json::Map::new();
    for &provider in providers {
        let entry = match provider {
            ProviderId::OpenAi => serde_json::json!({
                "type": "oauth",
                // Must NOT start with "sk-": Pi's isChatGPTSignIn() checks !apiKey.startsWith("sk-").
                "access": format!("{PLACEHOLDER_PREFIX}-openai"),
                "refresh": PLACEHOLDER_PREFIX,
                "expires": DUMMY_EXPIRES_MS,
                "clientId": PLACEHOLDER_PREFIX,
                "scopes": ["chatgpt.tokens.use.direct"],
            }),
            ProviderId::OpenAiCodex => serde_json::json!({
                "type": "oauth",
                "access": dummy_codex_access(),
                "refresh": PLACEHOLDER_PREFIX,
                "expires": DUMMY_EXPIRES_MS,
                "accountId": PLACEHOLDER_PREFIX,
            }),
            ProviderId::GoogleAiUltra => serde_json::json!({
                "type": "oauth",
                "access": format!("{PLACEHOLDER_PREFIX}-google-ai-ultra"),
                "refresh": PLACEHOLDER_PREFIX,
                "expires": DUMMY_EXPIRES_MS,
            }),
            ProviderId::Anthropic => serde_json::json!({
                "type": API_KEY_KIND,
                "key": format!("{PLACEHOLDER_PREFIX}-anthropic"),
            }),
        };
        map.insert(provider.as_str().to_owned(), entry);
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .expect("serializing placeholder JSON object cannot fail")
}

/// Thread-safe, cross-process `flock`-serialized store backed by
/// `~/.config/pithos/llm/auth.json`.
pub(crate) struct CredentialStore {
    auth_path: PathBuf,
    lock_path: PathBuf,
    cache: Mutex<BTreeMap<ProviderId, OAuthCredential>>,
    /// Access token strings rejected upstream with `401`, forcing a refresh on
    /// the next request even when `expires` is still in the future.
    stale_access: Mutex<BTreeMap<ProviderId, String>>,
}

impl CredentialStore {
    pub(crate) fn new(auth_path: PathBuf, initial: BTreeMap<ProviderId, OAuthCredential>) -> Self {
        let lock_path = auth_path.with_file_name(LOCK_FILE);
        Self {
            auth_path,
            lock_path,
            cache: Mutex::new(initial),
            stale_access: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn providers(&self) -> Vec<ProviderId> {
        self.cache
            .lock()
            .expect("credential cache mutex poisoned")
            .keys()
            .copied()
            .collect()
    }

    pub(crate) fn cached(&self, provider: ProviderId) -> Option<OAuthCredential> {
        self.cache
            .lock()
            .expect("credential cache mutex poisoned")
            .get(&provider)
            .cloned()
    }

    pub(crate) fn update_cache(&self, provider: ProviderId, cred: OAuthCredential) {
        self.stale_access
            .lock()
            .expect("stale access mutex poisoned")
            .remove(&provider);
        self.cache
            .lock()
            .expect("credential cache mutex poisoned")
            .insert(provider, cred);
    }

    /// Record that `access` was rejected upstream with `401` so the next
    /// request refreshes even if `expires` has not elapsed.
    pub(crate) fn mark_access_stale(&self, provider: ProviderId, access: &str) {
        self.stale_access
            .lock()
            .expect("stale access mutex poisoned")
            .insert(provider, access.to_owned());
    }

    pub(crate) fn stale_access(&self, provider: ProviderId) -> Option<String> {
        self.stale_access
            .lock()
            .expect("stale access mutex poisoned")
            .get(&provider)
            .cloned()
    }

    /// Run `op` under an exclusive `flock` on `auth.lock`. Reads the latest
    /// `auth.json` from disk first; if `op` returns `dirty = true`, writes the
    /// updated map atomically (`0600`) before releasing the lock.
    pub(crate) fn with_lock<T>(
        &self,
        op: impl FnOnce(&mut BTreeMap<String, serde_json::Value>) -> io::Result<(T, bool)>,
    ) -> io::Result<T> {
        with_locked_auth_file(&self.auth_path, &self.lock_path, op)
    }
}

/// Acquire `auth.lock` exclusively, read `auth_path` (if present and private
/// `0600`), invoke `op`, and atomically persist (`0600`) when `dirty` is true.
pub(crate) fn with_locked_auth_file<T>(
    auth_path: &Path,
    lock_path: &Path,
    op: impl FnOnce(&mut BTreeMap<String, serde_json::Value>) -> io::Result<(T, bool)>,
) -> io::Result<T> {
    let lock_file = open_lock_file(lock_path)?;
    FileExt::lock_exclusive(&lock_file)?;
    let mut map = read_locked_auth_map(auth_path)?;
    let (result, dirty) = op(&mut map)?;
    if dirty {
        write_auth_atomically(auth_path, &map)?;
    }
    let _ = FileExt::unlock(&lock_file);
    Ok(result)
}

fn open_lock_file(lock_path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no pointers and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "auth.lock must be a regular file owned by the current user",
        ));
    }
    Ok(file)
}

fn read_locked_auth_map(auth_path: &Path) -> io::Result<BTreeMap<String, serde_json::Value>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(auth_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no pointers and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o777 != 0o600 || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "auth.json must be a regular 0600 file owned by the current user with no hard links",
        ));
    }
    if meta.len() > MAX_AUTH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "auth.json exceeds maximum supported size",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_AUTH_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_AUTH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "auth.json exceeds maximum supported size",
        ));
    }
    if bytes.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "auth.json is not a JSON object"))
}

fn write_auth_atomically(
    auth_path: &Path,
    map: &BTreeMap<String, serde_json::Value>,
) -> io::Result<()> {
    let parent = auth_path
        .parent()
        .ok_or_else(|| io::Error::other("auth.json path has no parent directory"))?;
    let mut serialized = serde_json::to_vec_pretty(map)
        .map_err(|_| io::Error::other("cannot serialize auth.json"))?;
    serialized.push(b'\n');
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temp.write_all(&serialized)?;
    temp.as_file().sync_all()?;
    temp.persist(auth_path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Disposable P-256 JWK generated solely for unit tests (never a real key).
    pub(crate) fn test_dpop_key() -> DpopKey {
        DpopKey {
            kty: "EC".into(),
            crv: "P-256".into(),
            x: "IHDDE_LtRsqzKlveWM1TShfKQgsDx5gg5x2JNjQs6ls".into(),
            y: "UGxGopyd4juSHu_GhB0fSu0lEsK5GnAbYC7O68etc98".into(),
            d: "ZieEj4y5__qUOeAuhTKfKBkkB-SITwj1YMntgQFylPY".into(),
        }
    }

    pub(crate) fn test_google_client() -> GoogleClient {
        GoogleClient {
            id: "test-google-client-id".into(),
            secret: "test-google-client-secret".into(),
        }
    }

    pub(crate) fn fake_codex_jwt(account_id: &str) -> String {
        let payload = serde_json::json!({
            CODEX_JWT_CLAIM_PATH: { "chatgpt_account_id": account_id }
        })
        .to_string();
        format!(
            "eyJhbGciOiJSUzI1NiJ9.{}.sig",
            http::base64url(payload.as_bytes())
        )
    }

    #[test]
    fn dummy_auth_satisfies_pi_provider_invariants_without_secrets() {
        let raw = dummy_auth_json(&ProviderId::ALL);
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();

        let openai = parsed.get("openai").unwrap();
        assert_eq!(openai["type"], "oauth");
        assert_eq!(openai["expires"], DUMMY_EXPIRES_MS);
        let openai_access = openai["access"].as_str().unwrap();
        assert!(
            !openai_access.starts_with("sk-"),
            "openai OAuth dummy must not start with sk-"
        );

        let codex = parsed.get("openai-codex").unwrap();
        assert_eq!(codex["type"], "oauth");
        assert_eq!(codex["expires"], DUMMY_EXPIRES_MS);
        let codex_access = codex["access"].as_str().unwrap();
        // Verify segment 2 is valid standard base64 (as Pi's atob() expects).
        let parts: Vec<&str> = codex_access.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert!(!parts[1].contains('-') && !parts[1].contains('_'));
        assert_eq!(
            extract_codex_account_id(codex_access).as_deref(),
            Some(PLACEHOLDER_PREFIX)
        );

        let google = parsed.get("google-ai-ultra").unwrap();
        assert_eq!(google["type"], "oauth");
        assert_eq!(google["expires"], DUMMY_EXPIRES_MS);
        assert!(google.get("dpopKey").is_none());
        assert!(google.get("dpopNonce").is_none());
        assert!(google.get("client").is_none());

        let anthropic = parsed.get("anthropic").unwrap();
        assert_eq!(
            *anthropic,
            serde_json::json!({ "type": "api_key", "key": "pithos-broker-anthropic" })
        );

        // Dummy entries must be rejected as real credentials during validation.
        for (name, entry) in parsed.as_object().unwrap() {
            let single = serde_json::json!({ name: entry }).to_string();
            assert!(parse_auth_json(single.as_bytes()).is_err(), "{name}");
        }
    }

    #[test]
    fn anthropic_api_key_round_trips_in_pi_shape_and_unusable_keys_are_refused() {
        // Personal, service-account, and legacy keys have different prefixes.
        for key in ["sk-ant-usr-CANARY", "sk-ant-api03-CANARY"] {
            let entry = serde_json::json!({ "type": "api_key", "key": key });
            let raw = serde_json::json!({ "anthropic": entry }).to_string();
            let parsed = parse_auth_json(raw.as_bytes()).unwrap();
            let cred = &parsed[&ProviderId::Anthropic];
            assert_eq!(cred.access, key);
            assert_eq!(credential_to_value(cred).unwrap(), entry);
            assert!(!format!("{cred:?}").contains("CANARY"));
        }

        for entry in [
            serde_json::json!({ "type": "api_key", "key": "" }),
            serde_json::json!({ "type": "api_key", "key": "sk-ant-usr-CANARY x" }),
            serde_json::json!({ "type": "api_key", "key": "sk-ant-usr-CANARY\r\nx: y" }),
            serde_json::json!({ "type": "api_key", "key": "!op read CANARY" }),
            serde_json::json!({ "type": "api_key", "key": "${CANARY}" }),
            serde_json::json!({ "type": "api_key", "key": "sk-ant-oat01-CANARY" }),
            serde_json::json!({ "type": "api_key", "key": "sk-ant-admin01-CANARY" }),
            serde_json::json!({ "type": "api_key" }),
            serde_json::json!({ "type": "oauth", "access": "CANARY", "refresh": "r", "expires": 1 }),
        ] {
            let raw = serde_json::json!({ "anthropic": entry }).to_string();
            let error = parse_auth_json(raw.as_bytes()).unwrap_err();
            assert!(error.starts_with("anthropic: "), "{error}");
            assert!(!error.contains("CANARY"), "{error}");
        }
    }

    #[test]
    fn debug_formatting_redacts_secrets() {
        let cred = OAuthCredential {
            kind: "oauth".into(),
            access: "SUPER_SECRET_ACCESS".into(),
            refresh: "SUPER_SECRET_REFRESH".into(),
            expires: 1_800_000_000_000,
            client_id: Some("cid".into()),
            scopes: None,
            account_id: None,
            dpop_key: Some(test_dpop_key()),
            dpop_nonce: None,
            client: Some(test_google_client()),
            extra: BTreeMap::new(),
        };
        let rendered = format!("{cred:?} {:?} {:?}", test_dpop_key(), test_google_client());
        assert!(!rendered.contains("SUPER_SECRET_ACCESS"));
        assert!(!rendered.contains("SUPER_SECRET_REFRESH"));
        assert!(!rendered.contains("ZieEj4y5"));
        assert!(!rendered.contains("test-google-client-secret"));
    }

    #[test]
    fn locked_store_writes_atomically_with_0600_mode() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let auth_path = dir.path().join(AUTH_FILE);
        let store = CredentialStore::new(auth_path.clone(), BTreeMap::new());
        store
            .with_lock(|map| {
                map.insert(
                    "openai".into(),
                    serde_json::json!({
                        "type": "oauth",
                        "access": "real-access",
                        "refresh": "real-refresh",
                        "expires": 1_800_000_000_000_i64,
                        "clientId": "cid-1",
                    }),
                );
                Ok(((), true))
            })
            .unwrap();
        let meta = fs::symlink_metadata(&auth_path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let parsed = parse_auth_json(&fs::read(&auth_path).unwrap()).unwrap();
        assert!(parsed.contains_key(&ProviderId::OpenAi));
    }
}
