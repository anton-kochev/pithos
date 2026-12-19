//! Host-held LLM provider credentials. Pi in the container sees only
//! placeholder entries in `auth.json` and reaches configured LLM APIs through
//! a per-run host HTTPS proxy that refreshes tokens on the Mac and injects
//! real credentials upstream.

mod policy;
mod proxy;
mod refresh;
mod store;

pub use store::ProviderId;

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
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

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
pub(crate) struct LlmConfig(Setup);

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
enum Setup {
    Unconfigured,
    Unavailable(String),
    Configured {
        auth_path: PathBuf,
        credentials: BTreeMap<ProviderId, store::OAuthCredential>,
    },
}

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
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

    /// Start the LLM broker for one run. Failures leave Pi unbrokered and say
    /// so; they never stop the run.
    pub(crate) fn start(self, workspace: &Path) -> LlmSession {
        let (auth_path, credentials) = match self.0 {
            Setup::Unconfigured => return LlmSession::Unconfigured,
            Setup::Unavailable(reason) => return unavailable(&reason),
            Setup::Configured {
                auth_path,
                credentials,
            } => (auth_path, credentials),
        };
        if !cfg!(target_os = "macos") {
            let _ = (auth_path, credentials, workspace);
            return unavailable("the LLM broker runs on macOS only for now");
        }
        let providers: Vec<ProviderId> = credentials.keys().copied().collect();
        let store = store::CredentialStore::new(auth_path, credentials);
        match proxy::Broker::start(store).and_then(|broker| {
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

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
fn unavailable(reason: &str) -> LlmSession {
    eprintln!("» llm: broker unavailable: {reason}");
    LlmSession::Unavailable
}

/// The per-run CA certificate and placeholder `auth.json` in a private per-run
/// directory that no workspace can bind. Only these two files are mounted,
/// read-only.
#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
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

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
pub(crate) struct Ready {
    broker: proxy::Broker,
    files: tempfile::TempDir,
}

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
#[derive(Default)]
pub(crate) enum LlmSession {
    Ready(Ready),
    #[default]
    Unconfigured,
    Unavailable,
}

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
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

#[allow(dead_code)] // Wired into docker/run.rs in Commit 4.
fn proxy_url(broker: &proxy::Broker) -> String {
    format!(
        "http://{}:{}@{CONTAINER_HOST}:{}",
        crate::https_broker::connect::PROXY_USER,
        broker.token(),
        broker.port()
    )
}
