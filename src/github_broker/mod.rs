//! Host-held GitHub access. git and gh in Pi's container reach GitHub through
//! a per-run broker on the host. The broker adds the token itself and enforces
//! a small policy, so the token never enters the container.
mod http;
mod policy;
mod proxy;
mod tls;

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

/// Host directory of the broker's `.env` (`GITHUB_TOKEN=…`).
pub(crate) const ENV_DIR: &str = ".config/pithos/github";
const TOKEN_KEY: &str = "GITHUB_TOKEN";
const CA_TARGET: &str = "/run/pithos-github/ca.pem";
const SHIM_TARGET: &str = "/usr/local/bin/gh";
const STATUS: &str = "PITHOS_GITHUB_STATUS";
const PROXY: &str = "PITHOS_GITHUB_PROXY";
/// Docker Desktop's name for the host, as seen from a container.
const CONTAINER_HOST: &str = "host.docker.internal";
/// gh in the container sends this; the broker swaps in the real token.
const PLACEHOLDER_TOKEN: &str = "pithos-broker";

const GH_SHIM: &str = r#"#!/bin/sh
# Installed by Pithos for this run: gh reaches GitHub through the host's
# GitHub broker, which holds the token. See "GitHub broker" in the README.
if [ -z "${PITHOS_GITHUB_PROXY:-}" ]; then
  exec /usr/bin/gh "$@"
fi
export HTTPS_PROXY="$PITHOS_GITHUB_PROXY" https_proxy="$PITHOS_GITHUB_PROXY"
export SSL_CERT_DIR=/run/pithos-github
export GH_TOKEN=pithos-broker
export GH_CONFIG_DIR="${HOME:-/home/pi}/.config/gh-pithos"
unset GITHUB_TOKEN GH_ENTERPRISE_TOKEN GITHUB_ENTERPRISE_TOKEN GH_HOST NO_PROXY no_proxy
exec /usr/bin/gh "$@"
"#;

/// These stop launch: carrying on could expose the token file to Pi.
#[derive(Debug, thiserror::Error)]
pub enum GithubConfigError {
    #[error(
        "github broker: keep ~/.config/pithos/github/.env and the installed pithos executable outside every container bind mount"
    )]
    Mounted,
    #[error(
        "github broker: use a host-owned ~/.config/pithos/github directory (0700) and a regular .env file (0600, no links)"
    )]
    UnsafePath,
}

pub(crate) struct GithubConfig(Setup);

enum Setup {
    Unconfigured,
    Unavailable(&'static str),
    Configured(String),
}

impl GithubConfig {
    pub(crate) fn load(
        mounts: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<Self, GithubConfigError> {
        use crate::web_search::{PrivateEnv, PrivateEnvError};
        let Some(home) = crate::web_search::home() else {
            return Ok(Self(Setup::Unconfigured));
        };
        let setup = match crate::web_search::load_private_env(&home, ENV_DIR, mounts) {
            Ok(PrivateEnv::Missing) => Setup::Unconfigured,
            Ok(PrivateEnv::Unusable) => {
                Setup::Unavailable("~/.config/pithos/github/.env is not short KEY=VALUE lines")
            }
            Ok(PrivateEnv::Fields { fields, .. }) => parse(&fields),
            Err(PrivateEnvError::Mounted) => return Err(GithubConfigError::Mounted),
            Err(PrivateEnvError::UnsafePath) => return Err(GithubConfigError::UnsafePath),
        };
        Ok(Self(setup))
    }

    /// Start the broker for one run. Failures leave GitHub unbrokered (as
    /// before the broker existed) and say so; they never stop the run.
    pub(crate) fn start(self, push_branches: &[String], workspace: &Path) -> GithubSession {
        let token = match self.0 {
            Setup::Unconfigured => return GithubSession::Unconfigured,
            Setup::Unavailable(reason) => return unavailable(reason),
            Setup::Configured(token) => token,
        };
        if !cfg!(target_os = "macos") {
            let _ = (token, push_branches, workspace);
            return unavailable("the GitHub broker runs on macOS only for now");
        }
        let rules = policy::PushRules::new(push_branches.to_vec());
        match proxy::Broker::start(token, rules).and_then(|broker| {
            let files = write_files(&broker, workspace)?;
            Ok(Ready { broker, files })
        }) {
            Ok(ready) => {
                let branches = if push_branches.is_empty() {
                    "no branches".to_string()
                } else {
                    push_branches.join(", ")
                };
                eprintln!(
                    "» github: git and gh use the host's GitHub token through Pithos; Pi may push {branches}"
                );
                GithubSession::Ready(ready)
            }
            Err(error) => {
                eprintln!("» github: broker unavailable: {error}");
                GithubSession::Unavailable
            }
        }
    }
}

fn unavailable(reason: &str) -> GithubSession {
    eprintln!("» github: broker unavailable: {reason}");
    GithubSession::Unavailable
}

fn parse(fields: &BTreeMap<String, String>) -> Setup {
    if fields.keys().any(|key| key != TOKEN_KEY) {
        return Setup::Unavailable("~/.config/pithos/github/.env may hold only GITHUB_TOKEN");
    }
    match fields.get(TOKEN_KEY) {
        None => Setup::Unconfigured,
        Some(token) if token.is_empty() => Setup::Unconfigured,
        // Fine-grained tokens only: GitHub enforces their repository scope
        // and missing Workflows permission, which the broker relies on.
        Some(token) if !token.starts_with("github_pat_") => Setup::Unavailable(
            "GITHUB_TOKEN must be a fine-grained token (github_pat_...); see the README",
        ),
        Some(token) if crate::web_search::secret_value(token) => Setup::Configured(token.clone()),
        Some(_) => Setup::Unavailable("GITHUB_TOKEN is not a plausible token"),
    }
}

/// The CA certificate and gh shim, in a private per-run directory that no
/// workspace can bind. Only these two files are mounted, read-only.
fn write_files(broker: &proxy::Broker, workspace: &Path) -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    let files = crate::web_search::new_run_dir(workspace)?;
    for (name, contents, mode) in [
        ("github-ca.pem", broker.ca_pem(), 0o644),
        ("gh", GH_SHIM, 0o755),
    ] {
        let path = files.path().join(name);
        std::fs::write(&path, contents)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(files)
}

pub(crate) struct Ready {
    broker: proxy::Broker,
    files: tempfile::TempDir,
}

#[derive(Default)]
pub(crate) enum GithubSession {
    Ready(Ready),
    #[default]
    Unconfigured,
    Unavailable,
}

impl GithubSession {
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

    /// Git config entries for github.com, appended after the run's own.
    pub(crate) fn git_config(&self) -> Vec<(String, String)> {
        let Self::Ready(ready) = self else {
            return Vec::new();
        };
        let helper = format!(
            "!f() {{ test \"$1\" = get && printf 'username=x-access-token\\npassword={PLACEHOLDER_TOKEN}\\n'; }}; f"
        );
        [
            ("http.https://github.com/.proxy", proxy_url(&ready.broker)),
            ("http.https://github.com/.proxyAuthMethod", "basic".into()),
            ("http.https://github.com/.sslCAInfo", CA_TARGET.into()),
            // An empty helper drops any configured before, e.g. gh's own.
            ("credential.https://github.com.helper", String::new()),
            ("credential.https://github.com.helper", helper),
            (
                "url.https://github.com/.insteadOf",
                "git@github.com:".into(),
            ),
            (
                "url.https://github.com/.insteadOf",
                "ssh://git@github.com/".into(),
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }

    pub(crate) fn host_port(&self) -> Option<u16> {
        match self {
            Self::Ready(ready) => Some(ready.broker.port()),
            _ => None,
        }
    }

    /// Read-only binds: (host file, container path).
    pub(crate) fn mounts(&self) -> Vec<(PathBuf, &'static str)> {
        match self {
            Self::Ready(ready) => vec![
                (ready.files.path().join("github-ca.pem"), CA_TARGET),
                (ready.files.path().join("gh"), SHIM_TARGET),
            ],
            _ => Vec::new(),
        }
    }
}

fn proxy_url(broker: &proxy::Broker) -> String {
    format!(
        "http://{}:{}@{CONTAINER_HOST}:{}",
        proxy::PROXY_USER,
        broker.token(),
        broker.port()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_a_plausible_token_configures_the_broker() {
        assert!(matches!(parse(&fields(&[])), Setup::Unconfigured));
        assert!(matches!(
            parse(&fields(&[("GITHUB_TOKEN", "")])),
            Setup::Unconfigured
        ));
        assert!(matches!(
            parse(&fields(&[("GITHUB_TOKEN", "github_pat_abc")])),
            Setup::Configured(token) if token == "github_pat_abc"
        ));
        assert!(matches!(
            parse(&fields(&[("GITHUB_TOKEN", "github_pat_a\"b")])),
            Setup::Unavailable(_)
        ));
        assert!(matches!(
            parse(&fields(&[("GITHUB_TOKEN", "ghp_classic")])),
            Setup::Unavailable(_)
        ));
        assert!(matches!(
            parse(&fields(&[("GITHUB_TOKEN", "github_pat_x"), ("OTHER", "y")])),
            Setup::Unavailable(_)
        ));
    }

    #[test]
    fn the_gh_shim_runs_the_real_gh_through_the_broker() {
        assert!(GH_SHIM.starts_with("#!/bin/sh\n"));
        assert!(GH_SHIM.contains("export SSL_CERT_DIR=/run/pithos-github\n"));
        assert!(GH_SHIM.contains(&format!("export GH_TOKEN={PLACEHOLDER_TOKEN}\n")));
        assert!(GH_SHIM.ends_with("exec /usr/bin/gh \"$@\"\n"));
        assert_eq!(
            Path::new(CA_TARGET).parent(),
            Some(Path::new("/run/pithos-github"))
        );
    }
}
