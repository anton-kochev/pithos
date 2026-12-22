//! Host-held LLM provider credentials. Pi in the container sees only
//! placeholder entries in `auth.json` and reaches configured LLM APIs through
//! a per-run host HTTPS proxy that refreshes tokens on the Mac and injects
//! real credentials upstream.

mod policy;
mod proxy;
mod refresh;
mod store;

pub use store::{GoogleClient, ProviderId};

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Host directory holding `~/.config/pithos/llm/auth.json` and `auth.lock`.
pub(crate) const ENV_DIR: &str = ".config/pithos/llm";
const CA_TARGET: &str = "/run/pithos-llm/ca.pem";
const AUTH_TARGET: &str = "/run/pithos-llm/auth.json";
const STATUS: &str = "PITHOS_LLM_STATUS";
const PROXY: &str = "PITHOS_LLM_PROXY";
/// Docker Desktop's name for the host, as seen from a container.
const CONTAINER_HOST: &str = "host.docker.internal";

/// These stop launch: carrying on could expose the host `auth.json` to Pi.
#[derive(Debug, thiserror::Error)]
pub enum LlmConfigError {
    #[error(
        "llm broker: keep ~/.config/pithos/llm/auth.json and the installed pithos executable outside every container bind mount"
    )]
    Mounted,
    #[error(
        "llm broker: use a host-owned ~/.config/pithos/llm directory (0700) and a regular auth.json file (0600, no links)"
    )]
    UnsafePath,
}

pub(crate) struct LlmConfig(Setup);

enum Setup {
    Unconfigured,
    Unavailable(String),
    Configured {
        auth_path: PathBuf,
        credentials: BTreeMap<ProviderId, store::OAuthCredential>,
    },
}

impl LlmConfig {
    pub(crate) fn load(
        mounts: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<Self, LlmConfigError> {
        use crate::web_search::{PrivateEnvError, PrivateFile};
        let Some(home) = crate::web_search::home() else {
            return Ok(Self(Setup::Unconfigured));
        };
        let setup = match crate::web_search::load_private_file(
            &home,
            ENV_DIR,
            store::AUTH_FILE,
            store::MAX_AUTH_BYTES,
            mounts,
        ) {
            Ok(PrivateFile::Missing) => Setup::Unconfigured,
            Ok(PrivateFile::TooLarge) => {
                Setup::Unavailable("~/.config/pithos/llm/auth.json is too large".into())
            }
            Ok(PrivateFile::Loaded { bytes, path, .. }) => match store::parse_auth_json(&bytes) {
                Ok(credentials) if credentials.is_empty() => Setup::Unconfigured,
                Ok(credentials) => Setup::Configured {
                    auth_path: path,
                    credentials,
                },
                Err(reason) => Setup::Unavailable(reason),
            },
            Err(PrivateEnvError::Mounted) => return Err(LlmConfigError::Mounted),
            Err(PrivateEnvError::UnsafePath) => return Err(LlmConfigError::UnsafePath),
        };
        Ok(Self(setup))
    }

    /// OAuth `/login` hosts for the configured providers (empty when
    /// unconfigured or unavailable). Auto-allowed under egress mode so `/login`
    /// inside Pi stays usable.
    pub(crate) fn login_hosts(&self) -> Vec<&'static str> {
        let Setup::Configured { credentials, .. } = &self.0 else {
            return Vec::new();
        };
        let mut hosts: Vec<&'static str> =
            credentials.keys().filter_map(|p| p.login_host()).collect();
        hosts.sort_unstable();
        hosts.dedup();
        hosts
    }

    /// Start the LLM broker for one run. Failures leave Pi unbrokered and say
    /// so; they never stop the run. When `egress_policy` is supplied, the
    /// broker's blind-tunnel branch enforces it so non-LLM traffic cannot
    /// bypass the egress allowlist.
    pub(crate) fn start(
        self,
        workspace: &Path,
        egress_policy: Option<Arc<crate::egress_proxy::EgressPolicy>>,
    ) -> LlmSession {
        let (auth_path, credentials) = match self.0 {
            Setup::Unconfigured => return LlmSession::Unconfigured,
            Setup::Unavailable(reason) => return unavailable(&reason),
            Setup::Configured {
                auth_path,
                credentials,
            } => (auth_path, credentials),
        };
        if !cfg!(target_os = "macos") {
            let _ = (auth_path, credentials, workspace, egress_policy);
            return unavailable("the LLM broker runs on macOS only for now");
        }
        let providers: Vec<ProviderId> = credentials.keys().copied().collect();
        let store = store::CredentialStore::new(auth_path, credentials);
        match proxy::Broker::start(store, egress_policy).and_then(|broker| {
            let files = write_files(&broker, &providers, workspace)?;
            Ok(Ready { broker, files })
        }) {
            Ok(ready) => {
                let names: Vec<&str> = providers.iter().map(|p| p.as_str()).collect();
                eprintln!(
                    "» llm: Pi uses host-held credentials for {} through Pithos",
                    names.join(", ")
                );
                LlmSession::Ready(ready)
            }
            Err(error) => {
                eprintln!("» llm: broker unavailable: {error}");
                LlmSession::Unavailable
            }
        }
    }
}

fn unavailable(reason: &str) -> LlmSession {
    eprintln!("» llm: broker unavailable: {reason}");
    LlmSession::Unavailable
}

/// The per-run CA certificate and placeholder `auth.json` in a private per-run
/// directory that no workspace can bind. Only these two files are mounted,
/// read-only.
fn write_files(
    broker: &proxy::Broker,
    providers: &[ProviderId],
    workspace: &Path,
) -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    let files = crate::web_search::new_run_dir(workspace)?;
    let dummy = store::dummy_auth_json(providers);
    for (name, contents) in [
        ("llm-ca.pem", broker.ca_pem()),
        ("llm-auth.json", dummy.as_str()),
    ] {
        let path = files.path().join(name);
        std::fs::write(&path, contents)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(files)
}

pub(crate) struct Ready {
    broker: proxy::Broker,
    files: tempfile::TempDir,
}

#[derive(Default)]
pub(crate) enum LlmSession {
    Ready(Ready),
    #[default]
    Unconfigured,
    Unavailable,
}

impl LlmSession {
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    /// The proxy URL carries the run token, so values go through the Docker
    /// client's environment, never its argv.
    pub(crate) fn environment(&self) -> Vec<(String, String)> {
        match self {
            Self::Ready(ready) => vec![
                (STATUS.into(), "ready".into()),
                (PROXY.into(), proxy_url(&ready.broker)),
            ],
            Self::Unconfigured => vec![(STATUS.into(), "unconfigured".into())],
            Self::Unavailable => vec![(STATUS.into(), "unavailable".into())],
        }
    }

    pub(crate) fn host_port(&self) -> Option<u16> {
        match self {
            Self::Ready(ready) => Some(ready.broker.port()),
            _ => None,
        }
    }

    pub(crate) fn proxy_url(&self) -> Option<String> {
        match self {
            Self::Ready(ready) => Some(proxy_url(&ready.broker)),
            _ => None,
        }
    }

    /// Read-only binds: (host file, container path).
    pub(crate) fn mounts(&self) -> Vec<(PathBuf, &'static str)> {
        match self {
            Self::Ready(ready) => vec![
                (ready.files.path().join("llm-ca.pem"), CA_TARGET),
                (ready.files.path().join("llm-auth.json"), AUTH_TARGET),
            ],
            _ => Vec::new(),
        }
    }
}

fn proxy_url(broker: &proxy::Broker) -> String {
    format!(
        "http://{}:{}@{CONTAINER_HOST}:{}",
        crate::https_broker::connect::PROXY_USER,
        broker.token(),
        broker.port()
    )
}

/// Whether an imported provider entry is new or replaces a different host login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportChange {
    New,
    Updated,
}

/// One validated provider ready to import, with non-secret account identity
/// extracted for user confirmation.
#[derive(Debug, Clone)]
pub struct ImportCandidate {
    pub provider: ProviderId,
    pub change: ImportChange,
    pub identity: String,
    pub previous_identity: Option<String>,
    credential: store::OAuthCredential,
}

impl ImportCandidate {
    /// True when this replaces an existing host entry whose non-secret
    /// identity (email/accountId/clientId or public DPoP thumbprint) changed.
    pub fn identity_changed(&self) -> bool {
        self.previous_identity
            .as_deref()
            .is_some_and(|prev| prev != self.identity)
    }
}

/// Preview of what `pithos auth import` will write after confirmation.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub candidates: Vec<ImportCandidate>,
    pub unchanged: Vec<ProviderId>,
    pub skipped_placeholders: Vec<ProviderId>,
    pub ignored_unsupported: Vec<String>,
}

/// Expiry classification for `pithos auth status` (never carries token values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenExpiryState {
    Valid {
        remaining_minutes: i64,
    },
    ExpiringSoon,
    Expired,
    /// API keys: Pithos cannot see whether or when they expire.
    NoExpiry,
}

/// Safe metadata for one host-stored provider credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    pub provider: ProviderId,
    pub state: TokenExpiryState,
    pub missing_client: bool,
}

impl ImportPlan {
    /// True when this plan includes `google-ai-ultra`, which needs Pi's public
    /// Google Desktop OAuth client extracted from the trusted base image.
    pub fn needs_google_client(&self) -> bool {
        self.candidates
            .iter()
            .any(|candidate| candidate.provider == ProviderId::GoogleAiUltra)
    }

    /// Attach the Google OAuth client extracted from `BASE_IMAGE_REF` to all
    /// `google-ai-ultra` candidates in this plan.
    pub fn set_google_client(&mut self, client: GoogleClient) -> Result<(), String> {
        store::validate_google_client(&client)?;
        for candidate in &mut self.candidates {
            if candidate.provider == ProviderId::GoogleAiUltra {
                candidate.credential.client = Some(client.clone());
            }
        }
        Ok(())
    }
}

/// Extract `PI_GOOGLE_AI_ULTRA_CLIENT` (`clientId` and `clientSecret`) from
/// Pi's `dist/core/client-identity.js`. Never echoes values in error messages.
pub fn parse_google_client_identity(js: &str) -> Result<GoogleClient, String> {
    let marker = js
        .find("PI_GOOGLE_AI_ULTRA_CLIENT")
        .ok_or_else(|| "PI_GOOGLE_AI_ULTRA_CLIENT not found in client-identity.js".to_string())?;
    let after = &js[marker..];
    let open = after
        .find('{')
        .ok_or_else(|| "PI_GOOGLE_AI_ULTRA_CLIENT object literal not found".to_string())?;
    let body = &after[open + 1..];
    let close = body
        .find('}')
        .ok_or_else(|| "unterminated PI_GOOGLE_AI_ULTRA_CLIENT object literal".to_string())?;
    let object = &body[..close];

    let id = extract_js_string_field(object, "clientId")
        .ok_or_else(|| "missing clientId in PI_GOOGLE_AI_ULTRA_CLIENT".to_string())?;
    let secret = extract_js_string_field(object, "clientSecret")
        .ok_or_else(|| "missing clientSecret in PI_GOOGLE_AI_ULTRA_CLIENT".to_string())?;
    let client = GoogleClient { id, secret };
    store::validate_google_client(&client)?;
    Ok(client)
}

fn extract_js_string_field(object: &str, field: &str) -> Option<String> {
    let mut rest = object;
    while let Some(pos) = rest.find(field) {
        let before_ok = pos == 0
            || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                && rest.as_bytes()[pos - 1] != b'_';
        let after = &rest[pos + field.len()..];
        let trimmed = after.trim_start();
        if before_ok {
            if let Some(after_colon) = trimmed.strip_prefix(':') {
                let value_part = after_colon.trim_start();
                let quote = value_part.as_bytes().first().copied()?;
                if quote != b'"' && quote != b'\'' {
                    return None;
                }
                let inner = &value_part[1..];
                let end = inner.find(quote as char)?;
                let raw = &inner[..end];
                if raw.contains('\\') {
                    return None;
                }
                return Some(raw.to_owned());
            }
        }
        rest = after;
    }
    None
}

/// Summary of `~/.config/pithos/llm/auth.json` for `pithos auth status` and
/// `pithos info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    Unconfigured,
    UnsafePath,
    Invalid(String),
    Configured(Vec<ProviderStatus>),
}

/// Inspect raw `auth.json` bytes and build a confirmation plan before mutating
/// `~/.config/pithos/llm/auth.json`.
///
/// When `filter` is non-empty, only the named providers are considered (and
/// each named provider must be present as a real login). When `filter` is
/// empty, only supported entries that are new or differ from the host's
/// current `auth.json` are selected. Placeholder entries are always skipped.
pub fn prepare_import_from_bytes(
    bytes: &[u8],
    filter: &[ProviderId],
) -> Result<ImportPlan, String> {
    let home =
        crate::web_search::home().ok_or_else(|| "cannot locate host HOME directory".to_string())?;
    prepare_import_from_bytes_in(&home, bytes, filter)
}

/// Inspect a local host `auth.json` file and build a confirmation plan.
pub fn prepare_import_from_file(path: &Path, filter: &[ProviderId]) -> Result<ImportPlan, String> {
    use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt};
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > store::MAX_AUTH_BYTES {
        return Err(format!(
            "{} exceeds maximum supported size ({} bytes)",
            path.display(),
            store::MAX_AUTH_BYTES
        ));
    }
    let mut bytes = Vec::new();
    file.take(store::MAX_AUTH_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > store::MAX_AUTH_BYTES {
        return Err(format!(
            "{} exceeds maximum supported size ({} bytes)",
            path.display(),
            store::MAX_AUTH_BYTES
        ));
    }
    prepare_import_from_bytes(&bytes, filter)
}

/// Persist a confirmed [`ImportPlan`] into `~/.config/pithos/llm/auth.json`
/// under `auth.lock`.
pub fn apply_import(plan: &ImportPlan) -> Result<Vec<ProviderId>, String> {
    let home =
        crate::web_search::home().ok_or_else(|| "cannot locate host HOME directory".to_string())?;
    apply_import_in(&home, plan)
}

fn load_existing_host_creds(
    home: &Path,
) -> Result<BTreeMap<ProviderId, store::OAuthCredential>, String> {
    use crate::web_search::{PrivateEnvError, PrivateFile};
    match crate::web_search::load_private_file(
        home,
        ENV_DIR,
        store::AUTH_FILE,
        store::MAX_AUTH_BYTES,
        std::iter::empty::<&Path>(),
    ) {
        Ok(PrivateFile::Missing) => Ok(BTreeMap::new()),
        Ok(PrivateFile::TooLarge) => Err("~/.config/pithos/llm/auth.json is too large".into()),
        Ok(PrivateFile::Loaded { bytes, .. }) => store::parse_auth_json(&bytes),
        Err(PrivateEnvError::UnsafePath | PrivateEnvError::Mounted) => {
            Err(LlmConfigError::UnsafePath.to_string())
        }
    }
}

fn prepare_import_from_bytes_in(
    home: &Path,
    bytes: &[u8],
    filter: &[ProviderId],
) -> Result<ImportPlan, String> {
    let existing = load_existing_host_creds(home)?;
    let raw: BTreeMap<String, serde_json::Value> = serde_json::from_slice(bytes)
        .map_err(|_| "source auth.json must be a JSON object".to_string())?;
    let mut candidates = Vec::new();
    let mut unchanged = Vec::new();
    let mut skipped_placeholders = Vec::new();
    let mut ignored_unsupported = Vec::new();
    let mut found_filtered = std::collections::BTreeSet::new();

    for (key, value) in raw {
        let Some(provider) = ProviderId::parse(&key) else {
            ignored_unsupported.push(key);
            continue;
        };
        if !filter.is_empty() && !filter.contains(&provider) {
            continue;
        }
        if provider == ProviderId::Anthropic
            && filter.is_empty()
            && value.get("type").and_then(|v| v.as_str()) == Some("oauth")
        {
            ignored_unsupported.push(format!("{key} (Claude Pro/Max login)"));
            continue;
        }
        let mut cred = store::credential_from_value(provider, value)?;
        if store::is_placeholder(&cred) {
            skipped_placeholders.push(provider);
            continue;
        }
        if provider == ProviderId::GoogleAiUltra {
            // Never trust a `client` block coming from an untrusted source file
            // or volume; `pithos auth import` always populates it from the
            // trusted base image's `client-identity.js`.
            cred.client = None;
        }
        store::validate_credential(provider, &cred)?;
        if provider == ProviderId::OpenAiCodex
            && cred
                .account_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
        {
            cred.account_id = store::extract_codex_account_id(&cred.access);
        }
        found_filtered.insert(provider);
        match existing.get(&provider) {
            Some(current) if credentials_match_source(provider, current, &cred, filter) => {
                unchanged.push(provider);
            }
            Some(current) => {
                candidates.push(ImportCandidate {
                    provider,
                    change: ImportChange::Updated,
                    identity: describe_identity(provider, &cred),
                    previous_identity: Some(describe_identity(provider, current)),
                    credential: cred,
                });
            }
            None => {
                candidates.push(ImportCandidate {
                    provider,
                    change: ImportChange::New,
                    identity: describe_identity(provider, &cred),
                    previous_identity: None,
                    credential: cred,
                });
            }
        }
    }

    for &requested in filter {
        if !found_filtered.contains(&requested) {
            return Err(format!(
                "{requested}: no real login found in source (missing or still a Pithos placeholder)"
            ));
        }
    }

    Ok(ImportPlan {
        candidates,
        unchanged,
        skipped_placeholders,
        ignored_unsupported,
    })
}

fn credentials_match_source(
    provider: ProviderId,
    existing: &store::OAuthCredential,
    incoming: &store::OAuthCredential,
    filter: &[ProviderId],
) -> bool {
    if provider == ProviderId::GoogleAiUltra {
        // Re-import when host is missing Google client config, or when the
        // user explicitly asked for `--provider google-ai-ultra` (e.g. to
        // refresh client config after a base-image upgrade).
        if existing.client.is_none() || !filter.is_empty() {
            return false;
        }
        let mut normalized = existing.clone();
        normalized.client = None;
        return normalized == *incoming;
    }
    *existing == *incoming
}

fn apply_import_in(home: &Path, plan: &ImportPlan) -> Result<Vec<ProviderId>, String> {
    if plan.candidates.is_empty() {
        return Ok(Vec::new());
    }
    for candidate in &plan.candidates {
        if candidate.provider == ProviderId::GoogleAiUltra {
            let Some(client) = candidate.credential.client.as_ref() else {
                return Err(
                    "google-ai-ultra: missing Google OAuth client config from trusted base image"
                        .into(),
                );
            };
            store::validate_google_client(client)?;
        }
    }
    let dir = crate::web_search::ensure_private_dir(home, ENV_DIR)
        .map_err(|error| format!("cannot prepare ~/{ENV_DIR}: {error}"))?;
    let auth_path = dir.join(store::AUTH_FILE);
    let lock_path = dir.join(store::LOCK_FILE);
    let imported: Vec<ProviderId> = plan.candidates.iter().map(|c| c.provider).collect();
    store::with_locked_auth_file(&auth_path, &lock_path, |map| {
        for candidate in &plan.candidates {
            map.insert(
                candidate.provider.as_str().to_owned(),
                store::credential_to_value(&candidate.credential)?,
            );
        }
        Ok(((), true))
    })
    .map_err(|error| format!("cannot write {}: {error}", auth_path.display()))?;
    Ok(imported)
}

/// Extract non-secret account identity from a credential for user confirmation
/// before importing. Never includes token values or DPoP private keys.
fn describe_identity(provider: ProviderId, cred: &store::OAuthCredential) -> String {
    let claims = jwt_payload(&cred.access);
    let email = claims.as_ref().and_then(jwt_email);
    let sub = claims
        .as_ref()
        .and_then(|c| c.get("sub"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    match provider {
        ProviderId::OpenAiCodex => {
            let account = cred
                .account_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            match email {
                Some(email) => format!("email={email}, accountId={account}"),
                None => format!("accountId={account}"),
            }
        }
        ProviderId::OpenAi => {
            let client = cred
                .client_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            match (email, sub) {
                (Some(email), _) => format!("email={email}, clientId={client}"),
                (None, Some(sub)) => format!("sub={sub}, clientId={client}"),
                (None, None) => format!("clientId={client}"),
            }
        }
        ProviderId::GoogleAiUltra => {
            let thumbprint = cred
                .dpop_key
                .as_ref()
                .map(dpop_public_thumbprint)
                .unwrap_or_else(|| "unknown".into());
            format!(
                "dpop pubkey={thumbprint} (Google access token is opaque; confirm you just signed in)"
            )
        }
        ProviderId::Anthropic => {
            // Validated as ASCII. Short keys get no hint: four characters would
            // be too much of them.
            let hint = match cred.access.len() {
                0..24 => "",
                len => &cred.access[len - 4..],
            };
            format!("API key ending ...{hint}")
        }
    }
}

fn jwt_payload(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    let (_header, payload, _sig, None) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next())
    else {
        return None;
    };
    let decoded = crate::https_broker::http::decode_base64_any(payload)?;
    serde_json::from_slice(&decoded).ok()
}

fn jwt_email(claims: &serde_json::Value) -> Option<&str> {
    claims
        .get("https://api.openai.com/profile")
        .and_then(|p| p.get("email"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            claims
                .get("email")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
}

/// Short hex fingerprint of the public P-256 JWK (RFC 7638 canonical fields:
/// crv, kty, x, y — never private `d`).
fn dpop_public_thumbprint(key: &store::DpopKey) -> String {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::json!({
        "crv": key.crv,
        "kty": key.kty,
        "x": key.x,
        "y": key.y,
    })
    .to_string();
    let digest = Sha256::digest(canonical.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Remove one provider from `~/.config/pithos/llm/auth.json` under `auth.lock`.
/// Returns `Ok(true)` if the provider was present and removed, `Ok(false)` if
/// it was not stored.
pub fn logout_provider(provider: ProviderId) -> Result<bool, String> {
    let home =
        crate::web_search::home().ok_or_else(|| "cannot locate host HOME directory".to_string())?;
    logout_provider_in(&home, provider)
}

fn logout_provider_in(home: &Path, provider: ProviderId) -> Result<bool, String> {
    use crate::web_search::{PrivateEnvError, PrivateFile};
    let auth_path = match crate::web_search::load_private_file(
        home,
        ENV_DIR,
        store::AUTH_FILE,
        store::MAX_AUTH_BYTES,
        std::iter::empty::<&Path>(),
    ) {
        Ok(PrivateFile::Missing) => return Ok(false),
        Ok(PrivateFile::TooLarge) => {
            return Err("~/.config/pithos/llm/auth.json is too large".into());
        }
        Ok(PrivateFile::Loaded { path, .. }) => path,
        Err(PrivateEnvError::UnsafePath | PrivateEnvError::Mounted) => {
            return Err(LlmConfigError::UnsafePath.to_string());
        }
    };
    let lock_path = auth_path.with_file_name(store::LOCK_FILE);
    store::with_locked_auth_file(&auth_path, &lock_path, |map| {
        let removed = map.remove(provider.as_str()).is_some();
        Ok((removed, removed))
    })
    .map_err(|error| format!("cannot update {}: {error}", auth_path.display()))
}

/// Inspect `~/.config/pithos/llm/auth.json` without exposing any secret values.
pub fn host_status() -> HostStatus {
    let Some(home) = crate::web_search::home() else {
        return HostStatus::Unconfigured;
    };
    host_status_in(&home, refresh::now_ms())
}

fn host_status_in(home: &Path, now_ms: i64) -> HostStatus {
    use crate::web_search::{PrivateEnvError, PrivateFile};
    let bytes = match crate::web_search::load_private_file(
        home,
        ENV_DIR,
        store::AUTH_FILE,
        store::MAX_AUTH_BYTES,
        std::iter::empty::<&Path>(),
    ) {
        Ok(PrivateFile::Missing) => return HostStatus::Unconfigured,
        Ok(PrivateFile::TooLarge) => {
            return HostStatus::Invalid("~/.config/pithos/llm/auth.json is too large".into());
        }
        Ok(PrivateFile::Loaded { bytes, .. }) => bytes,
        Err(PrivateEnvError::UnsafePath | PrivateEnvError::Mounted) => {
            return HostStatus::UnsafePath;
        }
    };
    match store::parse_auth_json(&bytes) {
        Ok(creds) if creds.is_empty() => HostStatus::Unconfigured,
        Ok(creds) => {
            let statuses = creds
                .into_iter()
                .map(|(provider, cred)| {
                    let remaining_ms = cred.expires.saturating_sub(now_ms);
                    let state = if provider == ProviderId::Anthropic {
                        TokenExpiryState::NoExpiry
                    } else if remaining_ms <= 0 {
                        TokenExpiryState::Expired
                    } else if remaining_ms <= refresh::REFRESH_MARGIN_MS {
                        TokenExpiryState::ExpiringSoon
                    } else {
                        TokenExpiryState::Valid {
                            remaining_minutes: remaining_ms / 60_000,
                        }
                    };
                    let missing_client =
                        provider == ProviderId::GoogleAiUltra && cred.client.is_none();
                    ProviderStatus {
                        provider,
                        state,
                        missing_client,
                    }
                })
                .collect();
            HostStatus::Configured(statuses)
        }
        Err(reason) => HostStatus::Invalid(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt_with_claims(claims: serde_json::Value) -> String {
        format!(
            "eyJhbGciOiJSUzI1NiJ9.{}.sig-secret-canary",
            crate::https_broker::http::base64url(claims.to_string().as_bytes())
        )
    }

    #[test]
    fn import_plan_extracts_identities_defaults_to_changed_and_respects_provider_filter() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let future = 2_000_000_000_000_i64;
        let oa_jwt = jwt_with_claims(serde_json::json!({
            "email": "user@example.com",
            "sub": "user-123"
        }));
        let codex_jwt = jwt_with_claims(serde_json::json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-99" },
            "https://api.openai.com/profile": { "email": "codex@example.com" }
        }));
        let first = serde_json::json!({
            "openai": {
                "type": "oauth",
                "access": oa_jwt,
                "refresh": "real-oa-ref",
                "expires": future,
                "clientId": "cid-1",
            },
            "openai-codex": {
                "type": "oauth",
                "access": codex_jwt,
                "refresh": "real-codex-ref",
                "expires": future,
                "accountId": "acct-99",
            },
            "groq": {
                "type": "api_key",
                "key": "ignored-other",
            }
        });
        let plan1 =
            prepare_import_from_bytes_in(home.path(), first.to_string().as_bytes(), &[]).unwrap();
        assert_eq!(plan1.candidates.len(), 2);
        assert_eq!(plan1.candidates[0].provider, ProviderId::OpenAi);
        assert_eq!(plan1.candidates[0].change, ImportChange::New);
        assert!(plan1.candidates[0].identity.contains("user@example.com"));
        assert!(!plan1.candidates[0].identity.contains("sig-secret-canary"));
        assert_eq!(plan1.candidates[1].provider, ProviderId::OpenAiCodex);
        assert!(plan1.candidates[1].identity.contains("codex@example.com"));
        assert!(plan1.candidates[1].identity.contains("acct-99"));
        assert_eq!(plan1.ignored_unsupported, vec!["groq"]);

        let imported1 = apply_import_in(home.path(), &plan1).unwrap();
        assert_eq!(imported1, vec![ProviderId::OpenAi, ProviderId::OpenAiCodex]);

        // Re-importing the exact same openai entry plus a placeholder codex and
        // a new google-ai-ultra: default filter selects ONLY google-ai-ultra.
        let dpop = store::tests::test_dpop_key();
        let second = serde_json::json!({
            "openai": {
                "type": "oauth",
                "access": oa_jwt,
                "refresh": "real-oa-ref",
                "expires": future,
                "clientId": "cid-1",
            },
            "openai-codex": {
                "type": "oauth",
                "access": store::dummy_codex_access(),
                "refresh": "pithos-broker",
                "expires": store::DUMMY_EXPIRES_MS,
                "accountId": "pithos-broker",
            },
            "google-ai-ultra": {
                "type": "oauth",
                "access": "ya29.opaque-secret-token",
                "refresh": "real-g-ref",
                "expires": future - 10_000,
                "dpopKey": dpop,
            }
        });
        let mut plan2 =
            prepare_import_from_bytes_in(home.path(), second.to_string().as_bytes(), &[]).unwrap();
        assert_eq!(plan2.candidates.len(), 1);
        assert_eq!(plan2.candidates[0].provider, ProviderId::GoogleAiUltra);
        assert_eq!(plan2.candidates[0].change, ImportChange::New);
        assert!(plan2.needs_google_client());
        assert!(plan2.candidates[0].identity.contains("dpop pubkey="));
        assert!(
            !plan2.candidates[0]
                .identity
                .contains("ya29.opaque-secret-token")
        );
        assert!(!plan2.candidates[0].identity.contains(&dpop.d));
        assert_eq!(plan2.unchanged, vec![ProviderId::OpenAi]);
        assert_eq!(plan2.skipped_placeholders, vec![ProviderId::OpenAiCodex]);

        // Applying without attaching the Google client must be refused.
        assert!(apply_import_in(home.path(), &plan2).is_err());
        plan2
            .set_google_client(store::tests::test_google_client())
            .unwrap();

        // Explicit --provider filter for a placeholder must fail clearly.
        assert!(
            prepare_import_from_bytes_in(
                home.path(),
                second.to_string().as_bytes(),
                &[ProviderId::OpenAiCodex]
            )
            .is_err()
        );

        apply_import_in(home.path(), &plan2).unwrap();

        // Stored Google entry with client reports missing_client == false;
        // re-importing the identical source treats it as unchanged.
        let plan2_repeat =
            prepare_import_from_bytes_in(home.path(), second.to_string().as_bytes(), &[]).unwrap();
        assert!(plan2_repeat.candidates.is_empty());
        assert!(plan2_repeat.unchanged.contains(&ProviderId::GoogleAiUltra));

        // Updating openai-codex with a DIFFERENT accountId must flag identity_changed().
        let other_codex_jwt = jwt_with_claims(serde_json::json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-attacker" },
            "https://api.openai.com/profile": { "email": "other@example.com" }
        }));
        let swapped = serde_json::json!({
            "openai-codex": {
                "type": "oauth",
                "access": other_codex_jwt,
                "refresh": "other-ref",
                "expires": future + 1000,
                "accountId": "acct-attacker",
            },
            "openai": {
                "type": "oauth",
                "access": oa_jwt,
                "refresh": "rotated-oa-ref",
                "expires": future + 5000,
                "clientId": "cid-1",
            }
        });
        let plan3 =
            prepare_import_from_bytes_in(home.path(), swapped.to_string().as_bytes(), &[]).unwrap();
        let oa_update = plan3
            .candidates
            .iter()
            .find(|c| c.provider == ProviderId::OpenAi)
            .unwrap();
        assert!(!oa_update.identity_changed());
        let codex_update = plan3
            .candidates
            .iter()
            .find(|c| c.provider == ProviderId::OpenAiCodex)
            .unwrap();
        assert!(codex_update.identity_changed());
        assert!(
            codex_update
                .previous_identity
                .as_deref()
                .unwrap()
                .contains("acct-99")
        );

        let status = host_status_in(home.path(), future - 3_600_000);
        let HostStatus::Configured(entries) = status else {
            panic!("expected Configured, got {status:?}");
        };
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|e| !e.missing_client));

        // If host auth.json holds google-ai-ultra without `client`, status
        // reports missing_client == true and re-import offers to update it.
        let auth_path = home.path().join(ENV_DIR).join(store::AUTH_FILE);
        let mut raw_host: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&auth_path).unwrap()).unwrap();
        raw_host["google-ai-ultra"]
            .as_object_mut()
            .unwrap()
            .remove("client");
        std::fs::write(&auth_path, serde_json::to_vec_pretty(&raw_host).unwrap()).unwrap();
        let status_missing = host_status_in(home.path(), future - 3_600_000);
        let HostStatus::Configured(entries_missing) = status_missing else {
            panic!("expected Configured, got {status_missing:?}");
        };
        let g_status = entries_missing
            .iter()
            .find(|e| e.provider == ProviderId::GoogleAiUltra)
            .unwrap();
        assert!(g_status.missing_client);
        let repair_plan =
            prepare_import_from_bytes_in(home.path(), second.to_string().as_bytes(), &[]).unwrap();
        assert_eq!(repair_plan.candidates.len(), 1);
        assert_eq!(
            repair_plan.candidates[0].provider,
            ProviderId::GoogleAiUltra
        );
        assert_eq!(repair_plan.candidates[0].change, ImportChange::Updated);

        assert!(logout_provider_in(home.path(), ProviderId::OpenAi).unwrap());
        assert!(!logout_provider_in(home.path(), ProviderId::OpenAi).unwrap());
        let after = host_status_in(home.path(), future - 3_600_000);
        let HostStatus::Configured(entries) = after else {
            panic!("expected Configured, got {after:?}");
        };
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn anthropic_import_takes_api_keys_flags_swaps_and_ignores_subscription_logins() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let only = [ProviderId::Anthropic];
        let plan = |entry: serde_json::Value, filter: &[ProviderId]| {
            let raw = serde_json::json!({ "anthropic": entry }).to_string();
            prepare_import_from_bytes_in(home.path(), raw.as_bytes(), filter)
        };
        let key = |value: &str| serde_json::json!({ "type": "api_key", "key": value });
        let first_key = "sk-ant-usr-SECRET-CANARY-aaaa";

        let first = plan(key(first_key), &[]).unwrap();
        assert_eq!(first.candidates.len(), 1);
        assert_eq!(first.candidates[0].change, ImportChange::New);
        assert_eq!(first.candidates[0].identity, "API key ending ...aaaa");
        apply_import_in(home.path(), &first).unwrap();
        let stored: serde_json::Value = serde_json::from_slice(
            &std::fs::read(home.path().join(ENV_DIR).join(store::AUTH_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["anthropic"], key(first_key));

        assert_eq!(plan(key(first_key), &[]).unwrap().unchanged, only);
        let swapped = plan(key("sk-ant-usr-SECRET-CANARY-bbbb"), &[]).unwrap();
        assert!(swapped.candidates[0].identity_changed());

        let placeholder = plan(key("pithos-broker-anthropic"), &[]).unwrap();
        assert!(placeholder.candidates.is_empty());
        assert_eq!(placeholder.skipped_placeholders, only);

        let subscription = serde_json::json!({
            "type": "oauth", "access": "sk-ant-oat01-x", "refresh": "r", "expires": 1,
        });
        let ignored = plan(subscription.clone(), &[]).unwrap();
        assert!(ignored.candidates.is_empty());
        assert_eq!(
            ignored.ignored_unsupported,
            ["anthropic (Claude Pro/Max login)"]
        );
        let error = plan(subscription, &only).unwrap_err();
        assert!(error.contains("only API keys are supported"), "{error}");

        let HostStatus::Configured(entries) = host_status_in(home.path(), i64::MAX) else {
            panic!("expected Configured");
        };
        assert_eq!(entries[0].state, TokenExpiryState::NoExpiry);
    }

    #[test]
    fn google_client_identity_parser_extracts_id_and_secret_and_rejects_malformed() {
        let js = r#"
import { VERSION } from "../config.js";
export const PI_GOOGLE_AI_ULTRA_CLIENT = {
    clientId: "test-google-client-id",
    clientSecret: "test-google-client-secret",
};
"#;
        let parsed = parse_google_client_identity(js).unwrap();
        assert_eq!(parsed.id, "test-google-client-id");
        assert_eq!(parsed.secret, "test-google-client-secret");

        let single_quoted =
            "export const PI_GOOGLE_AI_ULTRA_CLIENT = { clientId: 'id-1', clientSecret: 'sec-1' };";
        let parsed_sq = parse_google_client_identity(single_quoted).unwrap();
        assert_eq!(parsed_sq.id, "id-1");
        assert_eq!(parsed_sq.secret, "sec-1");

        for bad in [
            "export const OTHER = {};",
            "export const PI_GOOGLE_AI_ULTRA_CLIENT = { clientId: \"only-id\" };",
            "export const PI_GOOGLE_AI_ULTRA_CLIENT = { clientId: \"\", clientSecret: \"sec\" };",
            "export const PI_GOOGLE_AI_ULTRA_CLIENT = { clientId: \"a b\", clientSecret: \"sec\" };",
        ] {
            assert!(parse_google_client_identity(bad).is_err(), "{bad}");
        }
    }
}
