mod egress;
pub use egress::{DomainPattern, EgressConfig, default_egress_hosts, egress};
mod error;
mod extras;
mod github;
pub use github::{DEFAULT_PUSH_BRANCHES, GithubPolicy, github};
mod host_access;
pub use host_access::{HostAccess, host_access};
mod pi;
mod sessions;
pub use sessions::{SessionStorage, session_storage};
mod toolchains;
mod version;

use saphyr::{LoadableYamlNode, ScalarOwned, YamlOwned};

pub use error::ConfigError;
use error::VALID_TOP_LEVEL;

/// Keys that only ever worked in the removed broker mode. [`load`] still
/// accepts them, so `build` and `info` are unaffected; `run` refuses them.
const REMOVED_BROKER_KEYS: [&str; 2] = ["postgres", "env"];

/// The first removed broker-mode key present at the top level, if any.
pub fn removed_broker_key(doc: &YamlOwned) -> Option<&'static str> {
    let mapping = doc.as_mapping()?;
    REMOVED_BROKER_KEYS
        .into_iter()
        .find(|name| mapping.iter().any(|(key, _)| key.as_str() == Some(name)))
}

fn first_or_empty(docs: Vec<YamlOwned>) -> YamlOwned {
    docs.into_iter()
        .next()
        .unwrap_or(YamlOwned::Value(ScalarOwned::Null))
}

/// Returns `(toolchains, extras, pi)` — `extras` and `pi` are `None` when their
/// keys are absent.
fn validate_top_level(
    doc: &YamlOwned,
) -> Result<(&YamlOwned, Option<&YamlOwned>, Option<&YamlOwned>), ConfigError> {
    let Some(mapping) = doc.as_mapping() else {
        // Null, scalar, or sequence — none of these carry a `toolchains` key.
        return Err(ConfigError::MissingToolchains);
    };

    // Reject presence before inspecting the value or reporting unrelated keys.
    if mapping
        .iter()
        .any(|(key, _)| key.as_str() == Some("browser"))
    {
        return Err(ConfigError::RemovedBrowser);
    }

    let mut toolchains: Option<&YamlOwned> = None;
    let mut extras: Option<&YamlOwned> = None;
    let mut pi: Option<&YamlOwned> = None;
    for (key, value) in mapping {
        let Some(name) = key.as_str() else {
            return Err(ConfigError::NonStringTopLevelKey);
        };
        if !VALID_TOP_LEVEL.contains(&name) {
            return Err(ConfigError::UnknownTopLevelKey {
                key: name.to_string(),
            });
        }
        match name {
            "toolchains" => toolchains = Some(value),
            "extras" => extras = Some(value),
            "pi" => pi = Some(value),
            _ => {}
        }
    }

    let toolchains = toolchains.ok_or(ConfigError::MissingToolchains)?;
    Ok((toolchains, extras, pi))
}

pub fn load(bytes: &[u8]) -> Result<YamlOwned, ConfigError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ConfigError::NotUtf8)?;
    let docs = YamlOwned::load_from_str(text).map_err(|e| {
        let m = e.marker();
        ConfigError::Parse {
            line: m.line(),
            col: m.col(),
            msg: e.to_string(),
        }
    })?;
    // Multi-doc rejection is deferred per the 1.1 plan — take the first.
    let doc = first_or_empty(docs);
    let (toolchains, extras, pi) = validate_top_level(&doc)?;
    toolchains::validate(toolchains)?;
    if let Some(extras) = extras {
        extras::validate(extras)?;
    }
    if let Some(pi) = pi {
        pi::validate(pi)?;
    }
    session_storage(&doc)?;
    host_access(&doc)?;
    github(&doc)?;
    egress(&doc)?;
    Ok(doc)
}
