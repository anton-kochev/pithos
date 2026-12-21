//! Opt-in deny-by-default outbound egress: host-side domain allowlist,
//! per-run denied-hosts log file, and standalone `CONNECT` proxy (when the LLM
//! broker is not active).

pub(crate) mod policy;
pub(crate) mod proxy;

pub(crate) use policy::EgressPolicy;

use crate::config::{DomainPattern, EgressConfig};
use std::{
    collections::BTreeSet,
    fs::OpenOptions,
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const CONTAINER_HOST: &str = "host.docker.internal";
const NO_PROXY_VALUE: &str = "localhost,127.0.0.1,::1,host.docker.internal";
/// Tells in-container tools that egress mode is on and `HTTPS_PROXY` is the
/// Pithos host proxy (`@pithos-kit/web` routes `web_fetch` through it).
const STATUS_ENV: &str = "PITHOS_EGRESS_STATUS";
const DENIED_LOG_FILE: &str = "egress-denied.log";

#[derive(Debug, thiserror::Error)]
pub enum EgressError {
    #[error("egress: deny-by-default egress runs on macOS only for now")]
    UnsupportedPlatform,
    #[error("egress: cannot start host proxy: {0}")]
    Io(#[from] io::Error),
}

/// Prepared policy and private host-only denied log before deciding whether
/// traffic flows through `llm_broker` (shared) or a standalone `Proxy`.
pub(crate) struct PreparedEgress {
    policy: Arc<EgressPolicy>,
    run_dir: tempfile::TempDir,
    log_path: PathBuf,
    defaults: bool,
    custom: Vec<String>,
}

impl PreparedEgress {
    /// Fail closed on non-macOS, create the private host-only denied-hosts log
    /// under `~/.pithos-run-files/run-.../egress-denied.log`, and assemble the
    /// effective allowlist (defaults + custom + active LLM `/login` hosts).
    pub(crate) fn prepare(
        config: &EgressConfig,
        default_hosts: &[DomainPattern],
        llm_login_hosts: &[&str],
        github_broker_active: bool,
        workspace: &Path,
    ) -> Result<Self, EgressError> {
        if !cfg!(target_os = "macos") {
            return Err(EgressError::UnsupportedPlatform);
        }
        Self::prepare_unchecked(
            config,
            default_hosts,
            llm_login_hosts,
            github_broker_active,
            workspace,
        )
        .map_err(EgressError::Io)
    }

    #[cfg(test)]
    pub(crate) fn prepare_for_test(
        config: &EgressConfig,
        default_hosts: &[DomainPattern],
        llm_login_hosts: &[&str],
        github_broker_active: bool,
        workspace: &Path,
    ) -> io::Result<Self> {
        Self::prepare_unchecked(
            config,
            default_hosts,
            llm_login_hosts,
            github_broker_active,
            workspace,
        )
    }

    fn prepare_unchecked(
        config: &EgressConfig,
        default_hosts: &[DomainPattern],
        llm_login_hosts: &[&str],
        github_broker_active: bool,
        workspace: &Path,
    ) -> io::Result<Self> {
        let mut allowed = BTreeSet::new();
        if config.defaults {
            allowed.extend(default_hosts.iter().cloned());
        }
        allowed.extend(config.allow.iter().cloned());
        for host in llm_login_hosts {
            if let Ok(pattern) = DomainPattern::parse(host) {
                allowed.insert(pattern);
            }
        }
        let run_dir = crate::web_search::new_run_dir(workspace)?;
        let log_path = run_dir.path().join(DENIED_LOG_FILE);
        let log_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&log_path)?;
        let policy = Arc::new(EgressPolicy::new(
            allowed.into_iter().collect(),
            github_broker_active,
            Some(log_file),
        ));
        let custom = config.allow.iter().map(ToString::to_string).collect();
        Ok(Self {
            policy,
            run_dir,
            log_path,
            defaults: config.defaults,
            custom,
        })
    }

    pub(crate) fn policy(&self) -> Arc<EgressPolicy> {
        Arc::clone(&self.policy)
    }

    /// Use when `llm_broker` is ready and will enforce this policy on its
    /// blind-tunnel branch (single proxy port).
    pub(crate) fn into_shared_with_llm(self) -> EgressSession {
        EgressSession {
            policy: self.policy,
            proxy: None,
            _run_dir: self.run_dir,
            log_path: self.log_path,
            defaults: self.defaults,
            custom: self.custom,
        }
    }

    /// Start the standalone `CONNECT` proxy when `llm_broker` is not active.
    pub(crate) fn start_standalone(self) -> Result<EgressSession, EgressError> {
        let proxy = proxy::Proxy::start(Arc::clone(&self.policy))?;
        Ok(EgressSession {
            policy: self.policy,
            proxy: Some(proxy),
            _run_dir: self.run_dir,
            log_path: self.log_path,
            defaults: self.defaults,
            custom: self.custom,
        })
    }
}

pub(crate) struct EgressSession {
    policy: Arc<EgressPolicy>,
    proxy: Option<proxy::Proxy>,
    _run_dir: tempfile::TempDir,
    log_path: PathBuf,
    defaults: bool,
    custom: Vec<String>,
}

impl EgressSession {
    pub(crate) fn host_port(&self) -> Option<u16> {
        self.proxy.as_ref().map(proxy::Proxy::port)
    }

    pub(crate) fn is_standalone(&self) -> bool {
        self.proxy.is_some()
    }

    /// Container proxy env vars plus the `PITHOS_EGRESS_STATUS=ready` marker.
    /// Values ride in Docker's client environment, never its argv. Pass `shared_proxy_url` when `llm_broker` owns the port.
    pub(crate) fn environment(&self, shared_proxy_url: Option<&str>) -> Vec<(String, String)> {
        let url = match (&self.proxy, shared_proxy_url) {
            (Some(proxy), _) => format!(
                "http://{}:{}@{CONTAINER_HOST}:{}",
                crate::https_broker::connect::PROXY_USER,
                proxy.token(),
                proxy.port()
            ),
            (None, Some(url)) => url.to_owned(),
            (None, None) => return Vec::new(),
        };
        vec![
            ("HTTPS_PROXY".into(), url.clone()),
            ("https_proxy".into(), url),
            ("NO_PROXY".into(), NO_PROXY_VALUE.into()),
            ("no_proxy".into(), NO_PROXY_VALUE.into()),
            (STATUS_ENV.into(), "ready".into()),
        ]
    }

    pub(crate) fn startup_message(&self) -> String {
        let mode = match (self.defaults, self.custom.is_empty()) {
            (true, true) => "defaults only".to_owned(),
            (true, false) => format!(
                "defaults + {} custom: {}",
                self.custom.len(),
                self.custom.join(", ")
            ),
            (false, true) => "custom only: none".to_owned(),
            (false, false) => format!("custom only: {}", self.custom.join(", ")),
        };
        format!(
            "deny-by-default active ({mode}; direct outbound & DNS blocked; live denied log: {}, removed at exit)",
            self.log_path.display()
        )
    }

    pub(crate) fn print_denial_summary(&self) {
        for line in self.policy.summary_lines() {
            eprintln!("» egress: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_egress_auto_allows_llm_login_hosts_even_without_defaults() {
        let workspace = tempfile::tempdir().unwrap();
        let config = EgressConfig {
            defaults: false,
            allow: vec![DomainPattern::parse("docs.rs").unwrap()],
        };
        let prepared = PreparedEgress::prepare_unchecked(
            &config,
            &[DomainPattern::parse("pypi.org").unwrap()],
            &["auth.openai.com"],
            false,
            workspace.path(),
        )
        .unwrap();
        let policy = prepared.policy();
        assert_eq!(policy.check_connect("docs.rs:443").unwrap(), "docs.rs");
        assert_eq!(
            policy.check_connect("auth.openai.com:443").unwrap(),
            "auth.openai.com"
        );
        assert!(policy.check_connect("pypi.org:443").is_err());
        assert!(policy.check_connect("oauth2.googleapis.com:443").is_err());

        let session = prepared.into_shared_with_llm();
        let msg = session.startup_message();
        assert!(msg.contains("custom only: docs.rs"), "{msg}");
        assert!(msg.contains(DENIED_LOG_FILE), "{msg}");
        assert!(session.log_path.is_file());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_prepare_fails_closed() {
        let workspace = tempfile::tempdir().unwrap();
        let err =
            PreparedEgress::prepare(&EgressConfig::default(), &[], &[], false, workspace.path())
                .err()
                .expect("must fail closed on non-macOS");
        assert!(matches!(err, EgressError::UnsupportedPlatform));
    }
}
