//! Host-owned OAuth credential store (`~/.config/pithos/llm/auth.json`),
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
const CODEX_JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";

/// Providers managed by the LLM broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderId {
    OpenAi,
    OpenAiCodex,
    GoogleAiUltra,
}

impl ProviderId {
    pub const ALL: [Self; 3] = [Self::OpenAi, Self::OpenAiCodex, Self::GoogleAiUltra];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCodex => "openai-codex",
            Self::GoogleAiUltra => "google-ai-ultra",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "openai" => Some(Self::OpenAi),
            "openai-codex" => Some(Self::OpenAiCodex),
            "google-ai-ultra" => Some(Self::GoogleAiUltra),
            _ => None,
        }
    }

    pub(crate) fn api_host(self) -> &'static str {
        match self {
            Self::OpenAi => "api.openai.com",
            Self::OpenAiCodex => "chatgpt.com",
            Self::GoogleAiUltra => "generativelanguage.googleapis.com",
        }
    }

    /// OAuth token/device host contacted from inside the container during
    /// `/login` (verified against Pi 1.10.0's OAuth modules).
    pub(crate) fn login_host(self) -> &'static str {
        match self {
            Self::OpenAi | Self::OpenAiCodex => "auth.openai.com",
            Self::GoogleAiUltra => "oauth2.googleapis.com",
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

/// One OAuth provider entry in `auth.json`, matching Pi 1.10.0's schema.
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
    }
    Ok(())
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
        let mut cred: OAuthCredential = serde_json::from_value(value)
            .map_err(|_| format!("{provider}: malformed OAuth credential"))?;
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

        // Dummy entries must be rejected as real credentials during validation.
        assert!(parse_auth_json(raw.as_bytes()).is_err());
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
