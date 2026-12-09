//! Durable metadata for fixed admission probes and Pi, never command/token storage.
//!
//! This owner acquires the journal's exclusive lease itself; do not open a second
//! Journal for the directory. Trusted stable parents and a local filesystem with
//! honest fsync/rename semantics are required, as for `journal`. Drop retains all
//! evidence. Callers must retain credentials and home-use debt while unsettled.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(test)]
pub(crate) mod managed_home;

use super::journal::{Admission, Journal, JournalError, MAX_RECORDS, Record, State};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 1024 * 1024;

/// Static diagnostics; no resource paths, daemon output or secrets.
#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    #[error("resource journal unavailable; retain evidence")]
    Journal,
    #[error("unsafe or corrupt resource manifest; retain evidence")]
    Invalid,
    #[error("resource persistence failed; reopen before mutation")]
    Storage,
}
impl From<JournalError> for ResourceError {
    fn from(_: JournalError) -> Self {
        Self::Journal
    }
}
impl From<std::io::Error> for ResourceError {
    fn from(_: std::io::Error) -> Self {
        Self::Storage
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PiHostAccess {
    Offline,
    DockerDesktop,
    LinuxHostGateway,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum ProbeKind {
    Account,
    Home {
        volume: String,
    },
    /// Seed a broker-created home volume from the image by copy-up.
    Provision {
        volume: String,
    },
    Credential {
        source: String,
    },
    /// The run's private bridge network. Not a container and has no image.
    Network,
    /// A project app container on the run network.
    App {
        network: String,
        logical: String,
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard_claim: Option<String>,
        /// The host guard's holder: this container joins its network
        /// namespace (`container:<id>`), which carries `network`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<String>,
    },
    /// The run's Postgres container on the run network; data on tmpfs.
    Postgres {
        network: String,
        database: String,
        /// The image's `VOLUME` paths, each covered by a tmpfs.
        volumes: Vec<String>,
        env_source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_connections: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard_claim: Option<String>,
        /// The host guard's holder: this container joins its network
        /// namespace (`container:<id>`), which carries `network`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<String>,
    },
    /// The detached Chromium sidecar on the run network.
    Browser {
        network: String,
        server_source: String,
        /// Always false for new runs. True only in journals written by releases
        /// with the interactive viewer; kept so their sidecars can be cleaned up.
        viewer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard_claim: Option<String>,
        /// The host guard's holder: this container joins its network
        /// namespace (`container:<id>`), which carries `network`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<String>,
    },
    /// Host mode's gateway on the run network: the Pi image's Node runs the
    /// bundled script, published on Mac loopback for the host Chrome only.
    BrowserGateway {
        network: String,
        script_source: String,
    },
    Pi {
        home_volume: String,
        workspace: String,
        /// Host-approved common directory at its original absolute path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shared_git: Option<String>,
        /// Links a split create/start run to its separate host admission intent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mount_claim: Option<String>,
        /// The independently admitted holder's claim, not its container ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guard_claim: Option<String>,
        credential_source: String,
        host_access: PiHostAccess,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser: Option<Box<PiBrowserSpec>>,
        /// The broker's Pi extension, bound read-only (workspace grant).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension_source: Option<String>,
        /// The `pi.extensions` manifest for the image entrypoint, bound read-only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extensions_list_source: Option<String>,
        /// Private env file for Pi (the run's database and search connection).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_source: Option<String>,
        /// Linux only: the bound search socket, not its bearer or provider key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web_search_source: Option<String>,
        /// The host guard's holder: this container joins its network
        /// namespace (`container:<id>`), which carries `network`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<String>,
    },
}

/// Pi's read-only browser client files (requires the run network).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiBrowserSpec {
    pub client_source: String,
    pub skills_source: String,
}
impl ProbeKind {
    fn valid(&self) -> bool {
        match self {
            Self::Account => true,
            Self::Home { volume } | Self::Provision { volume } => {
                crate::docker::VolumeName::new(volume).is_ok()
            }
            Self::Credential { source } => absolute_path(source),
            Self::Network => true,
            Self::App {
                network,
                logical,
                host,
                holder,
                guard_claim,
            } => {
                probe_name(network)
                    && holder.as_deref().is_none_or(full_id)
                    && guard_claim
                        .as_deref()
                        .is_none_or(|claim| full_id(claim) && holder.is_some())
                    && crate::broker::app::valid_app_name(logical)
                    && host.strip_prefix("pithos-app-").is_some_and(|v| {
                        v.len() == 32 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
            }
            Self::Browser {
                network,
                server_source,
                holder,
                viewer,
                guard_claim,
            } => {
                probe_name(network)
                    && absolute_path(server_source)
                    && holder.as_deref().is_none_or(full_id)
                    && guard_claim
                        .as_deref()
                        .is_none_or(|claim| full_id(claim) && holder.is_some() && !*viewer)
            }
            Self::BrowserGateway {
                network,
                script_source,
            } => probe_name(network) && absolute_path(script_source),
            Self::Postgres {
                network,
                database,
                volumes,
                env_source,
                max_connections,
                holder,
                guard_claim,
            } => {
                probe_name(network)
                    && holder.as_deref().is_none_or(full_id)
                    && guard_claim.as_deref().is_none_or(|claim| {
                        full_id(claim) && holder.as_deref().is_some_and(full_id)
                    })
                    && max_connections.is_none_or(|n| (20..=1000).contains(&n))
                    && !database.is_empty()
                    && volumes.len() <= 4
                    && volumes.iter().all(|v| absolute_path(v))
                    && absolute_path(env_source)
            }
            Self::Pi {
                home_volume,
                workspace,
                shared_git,
                mount_claim,
                guard_claim,
                credential_source,
                host_access,
                gateway,
                network,
                browser,
                extension_source,
                extensions_list_source,
                env_source,
                web_search_source,
                holder,
            } => {
                let mapping_valid = match (host_access, gateway.as_deref()) {
                    (PiHostAccess::LinuxHostGateway, Some(value)) => value
                        .parse::<std::net::Ipv4Addr>()
                        .is_ok_and(|ip| ip.is_private() && ip.to_string() == value),
                    (PiHostAccess::Offline | PiHostAccess::DockerDesktop, None) => true,
                    _ => false,
                };
                mapping_valid
                    && mount_claim.as_deref().is_none_or(full_id)
                    && (shared_git.is_none() || mount_claim.is_some())
                    && guard_claim.as_deref().is_none_or(|claim| {
                        full_id(claim)
                            && mount_claim.as_deref().is_some_and(|mount| mount != claim)
                            && holder.is_some()
                    })
                    && holder.as_deref().is_none_or(full_id)
                    && crate::docker::VolumeName::new(home_volume).is_ok()
                    && absolute_path(workspace)
                    && crate::docker::workspace::PiBinds::new(
                        Path::new(workspace),
                        shared_git.as_deref().map(Path::new),
                    )
                    .is_ok()
                    && absolute_path(credential_source)
                    && !Path::new(credential_source).starts_with(workspace)
                    && network.as_deref().is_none_or(probe_name)
                    && [
                        extension_source,
                        extensions_list_source,
                        env_source,
                        web_search_source,
                    ]
                    .iter()
                    .all(|source| {
                        source.as_deref().is_none_or(|p| {
                            absolute_path(p) && !Path::new(p).starts_with(workspace)
                        })
                    })
                    && (browser.is_none() || network.is_some())
                    && browser.as_ref().is_none_or(|b| {
                        [&b.client_source, &b.skills_source]
                            .into_iter()
                            .all(|p| absolute_path(p) && !Path::new(p).starts_with(workspace))
                    })
            }
        }
    }
}

/// Every owned container and network name: `pithos-probe-<32 hex>`.
pub(crate) fn probe_name(name: &str) -> bool {
    name.strip_prefix("pithos-probe-")
        .is_some_and(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Long-lived run services, live while Pi runs and removed at cleanup.
pub(crate) fn is_service(operation: &ProbeKind) -> bool {
    matches!(
        operation,
        ProbeKind::Network
            | ProbeKind::Browser { .. }
            | ProbeKind::BrowserGateway { .. }
            | ProbeKind::App { .. }
            | ProbeKind::Postgres { .. }
    )
}

pub(crate) fn absolute_path(source: &str) -> bool {
    source.starts_with('/')
        && source.len() <= 4096
        && !source.chars().any(char::is_control)
        && source[1..]
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbeSpec {
    pub image: String,
    pub uid: u32,
    pub gid: u32,
    pub operation: ProbeKind,
    pub program_digest: String,
}
impl ProbeSpec {
    pub fn digest(&self) -> Result<String, ResourceError> {
        let bytes = serde_json::to_vec(self).map_err(|_| ResourceError::Invalid)?;
        Ok(hex(&Sha256::digest(bytes)))
    }
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
pub(crate) fn full_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Local interactive disposition, not evidence of daemon completion.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub normal: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Resource {
    pub request_id: String,
    pub digest: String,
    pub selection: String,
    pub daemon_id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub image: String,
    pub spec: ProbeSpec,
    /// Host-owned association for a fixed helper, separate from request identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_mount_claim: Option<String>,
    pub observed_id: Option<String>,
    // Absent in older v1 snapshots: absence never infers that spawn did not occur.
    #[serde(default)]
    pub not_spawned: bool,
    pub local_reaped: bool,
    pub removed: bool,
    /// Durable single removal-attempt barrier for a claimed container.
    #[serde(default, skip_serializing_if = "is_false")]
    pub removal_open: bool,
    /// A claimed detached service stop has reached its one-attempt barrier.
    /// Retain the original Browser wire key for existing snapshots.
    #[serde(default, skip_serializing_if = "is_false")]
    pub browser_stop_open: bool,
    /// Separate durable evidence that the account-wide bind claim was settled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mount_settled: bool,
    pub indeterminate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_exit: Option<PiExit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_exit: Option<i64>,
}
fn is_false(value: &bool) -> bool {
    !*value
}

impl Resource {
    pub fn mount_claim(&self) -> Option<&str> {
        match &self.spec.operation {
            ProbeKind::Pi { mount_claim, .. } => mount_claim.as_deref(),
            _ => self.helper_mount_claim.as_deref(),
        }
    }

    pub(crate) fn guard_claim(&self) -> Option<&str> {
        match &self.spec.operation {
            ProbeKind::Pi { guard_claim, .. }
            | ProbeKind::Browser { guard_claim, .. }
            | ProbeKind::Postgres { guard_claim, .. }
            | ProbeKind::App { guard_claim, .. } => guard_claim.as_deref(),
            _ => None,
        }
    }
    pub(crate) fn claimed_detached_service(&self) -> bool {
        matches!(
            self.spec.operation,
            ProbeKind::Browser {
                guard_claim: Some(_),
                ..
            } | ProbeKind::Postgres {
                guard_claim: Some(_),
                ..
            } | ProbeKind::App {
                guard_claim: Some(_),
                ..
            }
        )
    }
    fn valid_mount_claim(&self) -> bool {
        (!self.browser_stop_open
            || (self.claimed_detached_service()
                && self.local_reaped
                && !self.not_spawned
                && self.observed_id.as_deref().is_some_and(full_id)))
            && (!self.removal_open
                || (self.mount_claim().is_some()
                    && self.local_reaped
                    && !self.not_spawned
                    && self.observed_id.as_deref().is_some_and(full_id)))
            && self.mount_claim().is_none_or(full_id)
            && self.helper_mount_claim.as_ref().is_none_or(|claim| {
                full_id(claim)
                    && (matches!(
                        self.spec.operation,
                        ProbeKind::Account
                            | ProbeKind::Home { .. }
                            | ProbeKind::Provision { .. }
                            | ProbeKind::Credential { .. }
                    ) || self.claimed_detached_service())
            })
            && (!self.claimed_detached_service()
                || self
                    .helper_mount_claim
                    .as_deref()
                    .is_some_and(|claim| Some(claim) != self.guard_claim()))
    }

    fn mounts_settled(&self) -> bool {
        self.mount_claim().is_none() || self.mount_settled
    }

    pub fn reconciled_state(&self) -> State {
        if self.indeterminate {
            State::Indeterminate
        } else if is_service(&self.spec.operation) && self.removed && self.local_reaped {
            // A service succeeds by being owned, then removed intact.
            if self.not_spawned {
                State::Failed
            } else {
                State::Succeeded
            }
        } else if self.removed
            && self.local_reaped
            && self
                .pi_exit
                .as_ref()
                .is_some_and(|e| e.normal && e.code == Some(0))
            && self.daemon_exit == Some(0)
        {
            State::Succeeded
        } else {
            State::Failed
        }
    }

    pub fn labels(run: &str, request: &str, name: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("io.pithos.probe.run".into(), run.into()),
            ("io.pithos.probe.request".into(), request.into()),
            ("io.pithos.probe.name".into(), name.into()),
        ])
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiGuardDebt {
    pub holder_claim: String,
    pub request: String,
    pub name: String,
    pub selection: String,
    pub daemon_id: String,
    pub settled: bool,
}
impl PiGuardDebt {
    fn valid(&self) -> bool {
        full_id(&self.holder_claim)
            && Self::valid_parent(&self.request, &self.name, &self.selection, &self.daemon_id)
    }
    fn valid_parent(request: &str, name: &str, selection: &str, daemon: &str) -> bool {
        full_id(selection)
            && probe_name(name)
            && !request.is_empty()
            && request.len() <= 64
            && request.as_bytes()[0].is_ascii_alphanumeric()
            && request
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && !daemon.is_empty()
            && daemon.len() <= 256
            && daemon
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
    }
    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.holder_claim == other.holder_claim
            && self.request == other.request
            && self.name == other.name
            && self.selection == other.selection
            && self.daemon_id == other.daemon_id
    }
    fn matches_resource(&self, r: &Resource) -> bool {
        r.request_id == self.request
            && r.name == self.name
            && r.selection == self.selection
            && r.daemon_id == self.daemon_id
            && r.guard_claim() == Some(self.holder_claim.as_str())
            && r.spec.operation.valid()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GuardParentKind {
    Pi,
    Browser,
    Postgres,
    App,
}
impl GuardParentKind {
    fn matches(self, r: &Resource) -> bool {
        matches!(
            (self, &r.spec.operation),
            (Self::Pi, ProbeKind::Pi { .. })
                | (Self::Browser, ProbeKind::Browser { .. })
                | (Self::Postgres, ProbeKind::Postgres { .. })
                | (Self::App, ProbeKind::App { .. })
        )
    }
}
/// Exact durable counterparts to independently retained live service proofs.
#[derive(Clone, Copy, Default)]
pub(crate) struct LiveServiceDebts<'a> {
    pub pi: Option<&'a PiGuardDebt>,
    pub postgres: Option<&'a PiGuardDebt>,
    pub browser: Option<&'a PiGuardDebt>,
}
impl<'a> LiveServiceDebts<'a> {
    fn get(self, kind: GuardParentKind) -> Option<&'a PiGuardDebt> {
        match kind {
            GuardParentKind::Postgres => self.postgres,
            GuardParentKind::Browser => self.browser,
            GuardParentKind::Pi => self.pi,
            GuardParentKind::App => None,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuardDebtEntry {
    kind: GuardParentKind,
    debt: PiGuardDebt,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuardDebtIdentity {
    kind: GuardParentKind,
    request: String,
    holder_claim: String,
}
impl GuardDebtIdentity {
    fn from_entry(entry: &GuardDebtEntry) -> Self {
        Self {
            kind: entry.kind,
            request: entry.debt.request.clone(),
            holder_claim: entry.debt.holder_claim.clone(),
        }
    }
}
fn guard_resource_valid(snapshot: &Snapshot, r: &Resource) -> bool {
    let mut matched = false;
    for (kind, guard) in snapshot.guards() {
        if r.mount_claim() == Some(guard.holder_claim.as_str()) {
            return false;
        }
        if r.request_id == guard.request
            || r.name == guard.name
            || r.guard_claim() == Some(guard.holder_claim.as_str())
        {
            if matched
                || !kind.matches(r)
                || !guard.matches_resource(r)
                || guard.settled && !guard_parent_closed(r)
            {
                return false;
            }
            matched = true;
        }
    }
    matched == r.guard_claim().is_some()
}
fn guard_parent_closed(r: &Resource) -> bool {
    r.local_reaped && r.removed && r.mount_settled && !r.indeterminate
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    run_id: String,
    resources: Vec<Resource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pi_guard: Option<PiGuardDebt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard_debts: Option<Vec<GuardDebtEntry>>,
    // The v3/v4 record names the expected parent kinds independently of the
    // entries. A lost pre-parent entry must not look like a smaller run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard_kinds: Option<Vec<GuardParentKind>>,
    // App is repeatable, so v5 records every expected debt identity rather
    // than only the kinds. Retain settled entries too until this run closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard_identities: Option<Vec<GuardDebtIdentity>>,
}
impl Snapshot {
    fn guards(&self) -> impl Iterator<Item = (GuardParentKind, &PiGuardDebt)> {
        self.pi_guard
            .iter()
            .map(|g| (GuardParentKind::Pi, g))
            .chain(self.guard_debts.iter().flatten().map(|g| (g.kind, &g.debt)))
    }
    fn guard(&self, kind: GuardParentKind) -> Option<&PiGuardDebt> {
        if kind == GuardParentKind::App {
            return None;
        }
        self.guards().find(|(k, _)| *k == kind).map(|(_, g)| g)
    }
    fn valid_guards(&self) -> bool {
        let schema = match self.version {
            1 => {
                self.pi_guard.is_none()
                    && self.guard_debts.is_none()
                    && self.guard_kinds.is_none()
                    && self.guard_identities.is_none()
            }
            2 => {
                self.pi_guard.is_some()
                    && self.guard_debts.is_none()
                    && self.guard_kinds.is_none()
                    && self.guard_identities.is_none()
            }
            3 | 4 => {
                self.pi_guard.is_none()
                    && self.guard_identities.is_none()
                    && self.guard_debts.as_ref().is_some_and(|g| {
                        !g.is_empty()
                            && g.iter().all(|entry| entry.kind != GuardParentKind::App)
                            && g.len() <= if self.version == 3 { 2 } else { 3 }
                            && if self.version == 3 {
                                g.iter().any(|e| e.kind == GuardParentKind::Browser)
                                    && g.iter().all(|e| e.kind != GuardParentKind::Postgres)
                            } else {
                                g.iter().any(|e| e.kind == GuardParentKind::Postgres)
                            }
                            && self.guard_kinds.as_ref().is_some_and(|kinds| {
                                kinds.iter().copied().eq(g.iter().map(|entry| entry.kind))
                            })
                    })
            }
            5 => {
                self.pi_guard.is_none()
                    && self.guard_kinds.is_none()
                    && self.guard_debts.as_ref().is_some_and(|entries| {
                        !entries.is_empty()
                            && entries.len() <= MAX_RECORDS
                            && entries
                                .iter()
                                .any(|entry| entry.kind == GuardParentKind::App)
                            && self.guard_identities.as_ref().is_some_and(|identities| {
                                identities
                                    .iter()
                                    .cloned()
                                    .eq(entries.iter().map(GuardDebtIdentity::from_entry))
                            })
                    })
            }
            _ => false,
        };
        let (mut kinds, mut requests, mut names, mut claims) = (
            vec![],
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
        let mut unsettled_origin = None;
        let mut open_app = false;
        schema
            && self.guards().all(|(kind, g)| {
                if !g.settled {
                    if kind == GuardParentKind::App {
                        if open_app {
                            return false;
                        }
                        open_app = true;
                    }
                    let origin = (&g.selection, &g.daemon_id);
                    if unsettled_origin.is_some_and(|prior| prior != origin) {
                        return false;
                    }
                    unsettled_origin = Some(origin);
                }
                if kind != GuardParentKind::App {
                    if kinds.contains(&kind) {
                        return false;
                    }
                    kinds.push(kind);
                }
                g.valid()
                    && requests.insert(&g.request)
                    && names.insert(&g.name)
                    && claims.insert(&g.holder_claim)
            })
    }
}

/// Exclusively leased, bounded metadata. No public arbitrary resource adoption.
pub struct ResourceManifest {
    journal: Journal,
    directory: PathBuf,
    directory_file: File,
    snapshot: Snapshot,
    poisoned: bool,
}
impl std::fmt::Debug for ResourceManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResourceManifest([redacted])")
    }
}

fn check_file(file: &File) -> Result<(), ResourceError> {
    let m = file.metadata()?;
    // SAFETY: scalar process query with no failure sentinel.
    if !m.is_file()
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o600
        || m.uid() != unsafe { libc::geteuid() }
        || m.len() > MAX_BYTES as u64
    {
        return Err(ResourceError::Invalid);
    }
    Ok(())
}

impl ResourceManifest {
    /// Open an existing owner-private 0700 directory and hold its journal lease.
    /// Snapshots are bounded, single-link 0600 files; publication syncs the file
    /// before rename and then the directory. Reopen restores both barriers.
    pub fn open(directory: &Path, run_id: &str) -> Result<Self, ResourceError> {
        Self::open_mode(directory, run_id, false)
    }
    pub(crate) fn open_mode(
        directory: &Path,
        run_id: &str,
        fresh_only: bool,
    ) -> Result<Self, ResourceError> {
        // An existing resource snapshot must already have its original
        // journal. An empty journal does not prove no pre-parent guard debt.
        let allow_initialize = match fs::symlink_metadata(directory.join("resources.json")) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
        #[cfg(test)]
        let allow_initialize = allow_initialize
            && match fs::symlink_metadata(directory.join(managed_home::NAME)) {
                Ok(_) => false,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                Err(error) => return Err(error.into()),
            };
        let journal =
            Journal::open_with_initialization(directory, run_id, allow_initialize, fresh_only)?;
        let directory = fs::canonicalize(directory)?;
        let directory_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(&directory)?;
        let existing = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join("resources.json"));
        let (snapshot, fresh) = match existing {
            Ok(mut file) => {
                check_file(&file)?;
                let mut bytes = Vec::new();
                (&mut file)
                    .take(MAX_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_BYTES {
                    return Err(ResourceError::Invalid);
                }
                let snapshot: Snapshot =
                    serde_json::from_slice(&bytes).map_err(|_| ResourceError::Invalid)?;
                if !snapshot.valid_guards() || snapshot.run_id != run_id {
                    return Err(ResourceError::Invalid);
                }
                file.sync_all()?;
                directory_file.sync_all()?;
                (snapshot, false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && journal.freshly_initialized() => {
                (
                    Snapshot {
                        version: 1,
                        run_id: run_id.to_owned(),
                        resources: Vec::new(),
                        pi_guard: None,
                        guard_debts: None,
                        guard_kinds: None,
                        guard_identities: None,
                    },
                    true,
                )
            }
            Err(_) => return Err(ResourceError::Invalid),
        };
        let mut owner = Self {
            journal,
            directory,
            directory_file,
            snapshot,
            poisoned: false,
        };
        owner.validate()?;
        if fresh {
            owner.commit(owner.snapshot.clone())?;
        }
        Ok(owner)
    }

    /// Operation history. Existing IDs, including successes, never authorize replay.
    pub fn records(&self) -> &[Record] {
        self.journal.records()
    }

    /// Whether credentials/home-use evidence may be released (also reap children).
    /// Settled apart from live run services (network, sidecar), which stay
    /// owned while Pi runs. Pi admission uses this; release uses is_settled.
    #[cfg(test)]
    pub(crate) fn is_settled_except_services(&self) -> bool {
        self.is_settled_except_services_with_browser(None)
    }
    #[cfg(test)]
    pub(crate) fn is_settled_except_services_with_browser(
        &self,
        browser: Option<&PiGuardDebt>,
    ) -> bool {
        self.is_settled_except_services_with_siblings(LiveServiceDebts {
            pi: None,
            postgres: None,
            browser,
        })
    }
    // Caller must independently prove live detached-start, health and guard
    // readiness. This method checks only the exact durable sibling facts.
    pub(crate) fn is_settled_except_services_with_siblings(
        &self,
        siblings: LiveServiceDebts<'_>,
    ) -> bool {
        let live_service = |request: &str| {
            self.snapshot.resources.iter().any(|r| {
                r.request_id == request && is_service(&r.spec.operation) && !r.indeterminate
            })
        };
        siblings.pi.is_none()
            && !self.poisoned
            && self.validate().is_ok()
            && [GuardParentKind::Postgres, GuardParentKind::Browser]
                .into_iter()
                .all(|kind| {
                    siblings
                        .get(kind)
                        .is_none_or(|debt| !debt.settled && self.snapshot.guard(kind) == Some(debt))
                })
            && self.snapshot.guards().all(|(kind, guard)| {
                guard.settled
                    || siblings.get(kind) == Some(guard)
                        && self.snapshot.resources.iter().any(|r| {
                            guard.matches_resource(r)
                                && r.observed_id.is_some()
                                && r.local_reaped
                                && !r.removed
                                && !r.removal_open
                                && !r.browser_stop_open
                                && !r.not_spawned
                                && !r.mount_settled
                                && !r.indeterminate
                                && self
                                    .journal
                                    .get(&r.request_id)
                                    .is_some_and(|j| j.state() == State::Running)
                        })
            })
            && self.snapshot.resources.iter().all(|r| {
                (is_service(&r.spec.operation) && !r.indeterminate)
                    || (r.removed && r.local_reaped && r.mounts_settled() && !r.indeterminate)
            })
            && self.journal.records().iter().all(|j| {
                matches!(
                    j.state(),
                    State::Succeeded | State::Failed | State::Cancelled
                ) || live_service(j.request_id())
            })
    }

    /// Durable subset for a fresh App on its owned network. A Pi exception
    /// is legal only for the exact attach-open parent supplied by a live
    /// owner; this predicate alone never establishes that live evidence.
    pub(crate) fn is_settled_except_app_predecessors(
        &self,
        siblings: LiveServiceDebts<'_>,
    ) -> bool {
        if self.poisoned
            || self.validate().is_err()
            || siblings.pi.is_none() && (siblings.postgres.is_some() || siblings.browser.is_some())
        {
            return false;
        }
        let running = |r: &Resource| {
            self.journal
                .get(&r.request_id)
                .is_some_and(|j| j.state() == State::Running)
        };
        let mut networks = self
            .snapshot
            .resources
            .iter()
            .filter(|r| r.spec.operation == ProbeKind::Network && !r.removed);
        let Some(network) = networks.next() else {
            return false;
        };
        if networks.next().is_some()
            || !running(network)
            || !network.local_reaped
            || network.observed_id.is_none()
            || network.indeterminate
        {
            return false;
        }
        let mut preceding = Vec::new();
        for kind in [
            GuardParentKind::Pi,
            GuardParentKind::Postgres,
            GuardParentKind::Browser,
        ] {
            let Some(debt) = siblings.get(kind) else {
                continue;
            };
            if debt.settled
                || self.snapshot.guard(kind) != Some(debt)
                || debt.selection != network.selection
                || debt.daemon_id != network.daemon_id
            {
                return false;
            }
            let Some(row) = self
                .snapshot
                .resources
                .iter()
                .find(|r| kind.matches(r) && debt.matches_resource(r))
            else {
                return false;
            };
            let same_network = match &row.spec.operation {
                ProbeKind::Pi {
                    network: Some(name),
                    ..
                }
                | ProbeKind::Postgres { network: name, .. }
                | ProbeKind::Browser { network: name, .. } => name == &network.name,
                _ => false,
            };
            if !same_network
                || row.mount_claim().is_none()
                || row.observed_id.is_none()
                || row.local_reaped != (kind != GuardParentKind::Pi)
                || row.removed
                || row.removal_open
                || row.browser_stop_open
                || row.mount_settled
                || row.not_spawned
                || row.indeterminate
                || row.pi_exit.is_some()
                || row.daemon_exit.is_some()
                || !running(row)
            {
                return false;
            }
            preceding.push(row);
        }
        self.snapshot
            .guards()
            .all(|(kind, debt)| debt.settled || siblings.get(kind) == Some(debt))
            && self.snapshot.resources.iter().all(|r| {
                r.request_id == network.request_id
                    || preceding.iter().any(|row| row.request_id == r.request_id)
                    || r.removed
                        && r.local_reaped
                        && r.mounts_settled()
                        && !r.indeterminate
                        && self.guard_settled_for(r)
            })
            && self.journal.records().iter().all(|j| {
                matches!(
                    j.state(),
                    State::Succeeded | State::Failed | State::Cancelled
                ) || j.request_id() == network.request_id && j.state() == State::Running
                    || preceding
                        .iter()
                        .any(|row| j.request_id() == row.request_id && j.state() == State::Running)
            })
    }

    pub fn is_settled(&self) -> bool {
        !self.poisoned
            && self.validate().is_ok()
            && self.snapshot.guards().all(|(_, guard)| guard.settled)
            && self
                .snapshot
                .resources
                .iter()
                .all(|r| r.removed && r.local_reaped && r.mounts_settled() && !r.indeterminate)
            && self.journal.records().iter().all(|r| {
                matches!(
                    r.state(),
                    State::Succeeded | State::Failed | State::Cancelled
                )
            })
    }

    fn validate(&self) -> Result<(), ResourceError> {
        if self.snapshot.resources.len() > MAX_RECORDS || !self.snapshot.valid_guards() {
            return Err(ResourceError::Invalid);
        }
        let mut names = std::collections::BTreeSet::new();
        let mut requests = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        let mut claims = std::collections::BTreeSet::new();
        for r in &self.snapshot.resources {
            let valid = self.journal.get(&r.request_id).is_some_and(|j| {
                j.digest() == r.digest
                    && match j.state() {
                        State::Queued => {
                            !r.local_reaped
                                && !r.removed
                                && !r.indeterminate
                                && r.observed_id.is_none()
                        }
                        State::Succeeded | State::Failed | State::Cancelled => {
                            r.removed
                                && r.mounts_settled()
                                && self.guard_settled_for(r)
                                && !r.indeterminate
                                && (j.state() != State::Succeeded || !r.not_spawned)
                        }
                        State::Indeterminate => r.indeterminate,
                        State::Running | State::CancelRequested | State::Reconciling => true,
                    }
            }) && r.digest == r.spec.digest()?
                && full_id(&r.selection)
                && full_id(&r.spec.program_digest)
                && r.spec.operation.valid()
                && r.valid_mount_claim()
                && guard_resource_valid(&self.snapshot, r)
                && r.mount_claim().is_none_or(|claim| claims.insert(claim))
                && r.pi_exit.as_ref().is_none_or(|e| {
                    matches!(r.spec.operation, ProbeKind::Pi { .. })
                        && r.local_reaped
                        && !r.not_spawned
                        && matches!(
                            (e.code, e.signal),
                            (Some(0..=255), None) | (None, Some(1..=127))
                        )
                        && (!e.normal || e.code.is_some())
                })
                && r.daemon_exit.is_none_or(|code| {
                    matches!(r.spec.operation, ProbeKind::Pi { .. })
                        && r.removed
                        && r.observed_id.is_some()
                        && (0..=255).contains(&code)
                })
                && (!matches!(r.spec.operation, ProbeKind::Pi { .. })
                    || self.journal.get(&r.request_id).is_none_or(|j| {
                        j.state() != State::Succeeded || r.reconciled_state() == State::Succeeded
                    }))
                && (if r.spec.operation == ProbeKind::Network {
                    r.image.is_empty()
                } else {
                    crate::docker::ImmutableImageId::new(&r.image).is_ok()
                })
                && r.spec.image == r.image
                && crate::docker::HostIdentity::new(r.spec.uid, r.spec.gid).is_ok()
                && r.daemon_id.len() <= 256
                && !r.daemon_id.is_empty()
                && r.daemon_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
                && probe_name(&r.name)
                && r.labels == Resource::labels(&self.snapshot.run_id, &r.request_id, &r.name)
                && r.observed_id
                    .as_ref()
                    .is_none_or(|id| full_id(id) && ids.insert((&r.daemon_id, id)))
                && (!r.not_spawned
                    || (r.local_reaped
                        && r.removed
                        && r.observed_id.is_none()
                        && !r.indeterminate))
                && (!r.removed || (r.local_reaped && (r.observed_id.is_some() || r.not_spawned)))
                && (!r.mount_settled || (r.mount_claim().is_some() && r.removed && r.local_reaped))
                && names.insert(&r.name)
                && requests.insert(&r.request_id);
            if !valid {
                return Err(ResourceError::Invalid);
            }
        }
        // A queued-only record can precede a failed manifest publication. It is
        // still non-replayable, but has no authority to invent a resource.
        if self
            .journal
            .records()
            .iter()
            .any(|j| j.state() != State::Queued && !requests.contains(&j.request_id().to_owned()))
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }

    /// Refuse an invalid prospective parent before preparing a guard claim.
    pub(crate) fn check_guard_parent_with_siblings(
        &self,
        kind: GuardParentKind,
        request: &str,
        name: &str,
        selection: &str,
        daemon: &str,
        siblings: LiveServiceDebts<'_>,
    ) -> Result<(), ResourceError> {
        self.verify_saved()?;
        let admissible = if kind == GuardParentKind::App
            && (siblings.pi.is_some() || siblings.postgres.is_some() || siblings.browser.is_some())
        {
            self.is_settled_except_app_predecessors(siblings)
        } else {
            self.is_settled_except_services_with_siblings(siblings)
        };
        if !admissible
            || (!matches!(kind, GuardParentKind::Pi | GuardParentKind::App)
                && siblings.browser.is_some())
            || (kind == GuardParentKind::Postgres && siblings.postgres.is_some())
            || [siblings.pi, siblings.postgres, siblings.browser]
                .into_iter()
                .flatten()
                .any(|g| g.selection != selection || g.daemon_id != daemon)
            || self.snapshot.guard(kind).is_some()
            || self.snapshot.guards().count() >= MAX_RECORDS
            || !PiGuardDebt::valid_parent(request, name, selection, daemon)
            || self.journal.get(request).is_some()
            || self.snapshot.resources.iter().any(|r| r.name == name)
            || self
                .snapshot
                .guards()
                .any(|(_, g)| g.request == request || g.name == name)
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }
    /// Record the guard's debt before holder creation, including failures
    /// that happen before a parent resource row can be published.
    #[cfg(test)]
    pub(crate) fn reserve_pi_guard(&mut self, debt: PiGuardDebt) -> Result<(), ResourceError> {
        self.reserve_guard(GuardParentKind::Pi, debt, None)
    }
    #[cfg(test)]
    pub(crate) fn reserve_browser_guard(&mut self, debt: PiGuardDebt) -> Result<(), ResourceError> {
        self.reserve_guard(GuardParentKind::Browser, debt, None)
    }
    #[cfg(test)]
    fn reserve_pi_guard_with_browser(
        &mut self,
        debt: PiGuardDebt,
        browser: &PiGuardDebt,
    ) -> Result<(), ResourceError> {
        self.reserve_guard(GuardParentKind::Pi, debt, Some(browser))
    }
    pub(crate) fn reserve_guard(
        &mut self,
        kind: GuardParentKind,
        debt: PiGuardDebt,
        browser: Option<&PiGuardDebt>,
    ) -> Result<(), ResourceError> {
        self.reserve_guard_with_siblings(
            kind,
            debt,
            LiveServiceDebts {
                pi: None,
                postgres: None,
                browser,
            },
        )
    }
    pub(crate) fn reserve_guard_with_siblings(
        &mut self,
        kind: GuardParentKind,
        debt: PiGuardDebt,
        siblings: LiveServiceDebts<'_>,
    ) -> Result<(), ResourceError> {
        self.check_guard_parent_with_siblings(
            kind,
            &debt.request,
            &debt.name,
            &debt.selection,
            &debt.daemon_id,
            siblings,
        )?;
        if !debt.valid()
            || debt.settled
            || self
                .snapshot
                .guards()
                .any(|(_, g)| g.holder_claim == debt.holder_claim)
            || self
                .snapshot
                .resources
                .iter()
                .any(|r| r.mount_claim() == Some(debt.holder_claim.as_str()))
        {
            return Err(ResourceError::Invalid);
        }
        let mut next = self.snapshot.clone();
        if kind == GuardParentKind::Pi && next.version == 1 {
            next.version = 2;
            next.pi_guard = Some(debt);
        } else {
            next.version = if kind == GuardParentKind::App || next.version == 5 {
                5
            } else if kind == GuardParentKind::Postgres || next.version == 4 {
                4
            } else {
                3
            };
            let guards = next.guard_debts.get_or_insert_with(Vec::new);
            if let Some(pi) = next.pi_guard.take() {
                guards.push(GuardDebtEntry {
                    kind: GuardParentKind::Pi,
                    debt: pi,
                });
            }
            guards.push(GuardDebtEntry { kind, debt });
            if next.version == 5 {
                next.guard_kinds = None;
                next.guard_identities =
                    Some(guards.iter().map(GuardDebtIdentity::from_entry).collect());
            } else {
                next.guard_kinds = Some(guards.iter().map(|entry| entry.kind).collect());
            }
        }
        if !next.valid_guards() {
            return Err(ResourceError::Invalid);
        }
        self.commit(next)
    }
    pub(crate) fn guard(&self, kind: GuardParentKind) -> Option<&PiGuardDebt> {
        self.snapshot.guard(kind)
    }
    pub(crate) fn unsettled_app_guard(&self) -> Option<&PiGuardDebt> {
        // App history is repeatable, but admission permits only one open
        // lifetime. The returned identity is never a kind-only settlement.
        self.snapshot.guards().find_map(|(kind, debt)| {
            (kind == GuardParentKind::App && !debt.settled).then_some(debt)
        })
    }
    pub(crate) fn has_unsettled_app_guard(&self) -> bool {
        self.unsettled_app_guard().is_some()
    }
    pub(crate) fn unsettled_guard_count(&self) -> usize {
        self.snapshot
            .guards()
            .filter(|(_, debt)| !debt.settled)
            .count()
    }
    #[cfg(test)]
    pub(crate) fn pi_guard(&self) -> Option<&PiGuardDebt> {
        self.guard(GuardParentKind::Pi)
    }
    #[cfg(test)]
    pub(crate) fn browser_guard(&self) -> Option<&PiGuardDebt> {
        self.snapshot.guard(GuardParentKind::Browser)
    }
    pub(crate) fn guard_for_claim(&self, claim: &str) -> Option<(GuardParentKind, &PiGuardDebt)> {
        self.snapshot
            .guards()
            .find(|(_, g)| g.holder_claim == claim)
    }
    #[cfg(test)]
    pub(crate) fn settle_browser_guard(&mut self, debt: &PiGuardDebt) -> Result<(), ResourceError> {
        self.settle_guard(GuardParentKind::Browser, debt)
    }
    /// Read exact durable parent metadata while this owner retains its lease.
    pub(crate) fn verify_saved(&self) -> Result<(), ResourceError> {
        if self.poisoned {
            return Err(ResourceError::Storage);
        }
        self.validate()?;
        self.journal.verify_saved()?;
        let current = fs::symlink_metadata(&self.directory)?;
        let held = self.directory_file.metadata()?;
        if !current.is_dir()
            || current.dev() != held.dev()
            || current.ino() != held.ino()
            || current.mode() & 0o7777 != 0o700
            || current.uid() != held.uid()
        {
            return Err(ResourceError::Invalid);
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.directory.join("resources.json"))?;
        check_file(&file)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(ResourceError::Invalid);
        }
        let saved: Snapshot = serde_json::from_slice(&bytes).map_err(|_| ResourceError::Invalid)?;
        if serde_json::to_vec(&saved).map_err(|_| ResourceError::Invalid)?
            != serde_json::to_vec(&self.snapshot).map_err(|_| ResourceError::Invalid)?
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }
    fn guard_settled_for(&self, r: &Resource) -> bool {
        r.guard_claim().is_none_or(|claim| {
            self.guard_for_claim(claim).is_some_and(|(kind, guard)| {
                kind.matches(r) && guard.settled && guard.matches_resource(r)
            })
        })
    }
    /// Called only after the exact live or reopened guard owner has settled.
    #[cfg(test)]
    pub(crate) fn settle_pi_guard(&mut self, debt: &PiGuardDebt) -> Result<(), ResourceError> {
        self.settle_guard(GuardParentKind::Pi, debt)
    }
    pub(crate) fn settle_guard(
        &mut self,
        kind: GuardParentKind,
        debt: &PiGuardDebt,
    ) -> Result<(), ResourceError> {
        if self.poisoned {
            return Err(ResourceError::Storage);
        }
        self.verify_saved()?;
        let mut next = self.snapshot.clone();
        let guard = if next.version == 2 && kind == GuardParentKind::Pi {
            next.pi_guard.as_mut()
        } else {
            next.guard_debts
                .as_mut()
                .and_then(|g| {
                    g.iter_mut()
                        .find(|entry| entry.kind == kind && entry.debt.same_identity(debt))
                })
                .map(|entry| &mut entry.debt)
        }
        .filter(|g| g.same_identity(debt))
        .ok_or(ResourceError::Invalid)?;
        if guard.settled {
            return Ok(());
        }
        if next
            .resources
            .iter()
            .find(|r| r.request_id == guard.request)
            .is_some_and(|r| {
                !kind.matches(r) || !guard.matches_resource(r) || !guard_parent_closed(r)
            })
        {
            return Err(ResourceError::Invalid);
        }
        guard.settled = true;
        self.commit(next)
    }
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    // A queued resource may have been published immediately before a crash.
    // Only reconciliation uses this transition, never to authorize execution.
    pub(crate) fn enter_resource_recovery(&mut self, request: &str) -> Result<(), ResourceError> {
        if self
            .journal
            .get(request)
            .ok_or(ResourceError::Invalid)?
            .state()
            == State::Queued
        {
            self.transition(request, State::Running)?;
        }
        Ok(())
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }
    pub(crate) fn run_id(&self) -> &str {
        &self.snapshot.run_id
    }
    pub(crate) fn resources(&self) -> &[Resource] {
        &self.snapshot.resources
    }
    pub(crate) fn known(&self, request: &str, spec: &ProbeSpec) -> Result<bool, ResourceError> {
        if self.poisoned {
            return Err(ResourceError::Storage);
        }
        match self.journal.get(request) {
            Some(record) if record.digest() == spec.digest()? => Ok(true),
            Some(_) => Err(ResourceError::Journal),
            None => Ok(false),
        }
    }
    pub(crate) fn begin(&mut self, resource: Resource) -> Result<(), ResourceError> {
        if self.poisoned {
            return Err(ResourceError::Storage);
        }
        if !resource.valid_mount_claim()
            || !guard_resource_valid(&self.snapshot, &resource)
            || resource.guard_claim().is_some_and(|claim| {
                self.snapshot
                    .guards()
                    .any(|(_, g)| g.holder_claim == claim && g.settled)
            })
            || resource.mount_claim().is_some_and(|claim| {
                self.snapshot
                    .resources
                    .iter()
                    .any(|r| r.mount_claim() == Some(claim))
            })
        {
            return Err(ResourceError::Invalid);
        }
        let admission = self.journal.admit(&resource.request_id, &resource.digest);
        if admission.is_err() {
            self.poisoned = true;
        }
        if !matches!(admission?, Admission::New(_)) {
            return Err(ResourceError::Journal);
        }
        let request = resource.request_id.clone();
        let mut next = self.snapshot.clone();
        next.resources.push(resource);
        self.commit(next)?;
        self.transition(&request, State::Running)?;
        Ok(())
    }
    pub(crate) fn update(&mut self, resource: Resource) -> Result<(), ResourceError> {
        let mut next = self.snapshot.clone();
        let slot = next
            .resources
            .iter_mut()
            .find(|r| r.request_id == resource.request_id)
            .ok_or(ResourceError::Invalid)?;
        if !resource.valid_mount_claim()
            || !guard_resource_valid(&self.snapshot, &resource)
            || slot.guard_claim() != resource.guard_claim()
            || (slot.guard_claim().is_some()
                && (slot.not_spawned && !resource.not_spawned
                    || slot.removed
                        && (!resource.local_reaped
                            || slot.observed_id != resource.observed_id
                            || slot.not_spawned != resource.not_spawned)
                    || resource.not_spawned
                        && (!resource.local_reaped
                            || !resource.removed
                            || resource.observed_id.is_some()
                            || resource.indeterminate)
                    || resource.removed
                        && (!resource.local_reaped
                            || (!resource.not_spawned
                                && resource
                                    .observed_id
                                    .as_deref()
                                    .is_none_or(|id| !full_id(id))))
                    || resource.mount_settled && (!resource.local_reaped || !resource.removed)))
            || slot.mount_claim() != resource.mount_claim()
            || (slot.removal_open
                && (!resource.removal_open || slot.observed_id != resource.observed_id))
            || (slot.browser_stop_open
                && (!resource.browser_stop_open || slot.observed_id != resource.observed_id))
            || ((slot.helper_mount_claim.is_some() || slot.guard_claim().is_some())
                && (slot.digest != resource.digest
                    || (slot.guard_claim().is_some()
                        && slot.spec.digest()? != resource.spec.digest()?)
                    || slot.name != resource.name
                    || slot.selection != resource.selection
                    || slot.daemon_id != resource.daemon_id
                    || slot.labels != resource.labels
                    || slot.image != resource.image
                    || slot
                        .observed_id
                        .as_ref()
                        .is_some_and(|id| Some(id) != resource.observed_id.as_ref())
                    || slot.removed && !resource.removed
                    || slot.mount_settled && !resource.mount_settled))
        {
            return Err(ResourceError::Invalid);
        }
        *slot = resource;
        self.commit(next)
    }
    pub(crate) fn finish(&mut self, request: &str, state: State) -> Result<(), ResourceError> {
        if matches!(state, State::Succeeded | State::Failed | State::Cancelled) {
            if let Some(resource) = self
                .snapshot
                .resources
                .iter()
                .find(|r| r.request_id == request && r.guard_claim().is_some())
            {
                self.verify_saved()?;
                if !self.guard_settled_for(resource) {
                    return Err(ResourceError::Invalid);
                }
            }
        }
        let old = self
            .journal
            .get(request)
            .ok_or(ResourceError::Invalid)?
            .state();
        if matches!(
            old,
            State::Running | State::CancelRequested | State::Reconciling
        ) {
            self.transition(request, state)?;
        }
        Ok(())
    }

    fn transition(&mut self, request: &str, state: State) -> Result<(), ResourceError> {
        let result = self.journal.transition(request, state);
        if result.is_err() {
            self.poisoned = true;
        }
        result?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_guard_debt(&self) {
        FAIL_NEXT_GUARD_DEBT.with(|flag| flag.set(true));
    }
    #[cfg(test)]
    pub(crate) fn fail_next_mount_settlement(&self) {
        FAIL_NEXT_MOUNT_SETTLEMENT.with(|flag| flag.set(true));
    }

    #[cfg(test)]
    pub(crate) fn fail_next_startup_closure(&self) {
        FAIL_NEXT_STARTUP_CLOSURE.with(|flag| flag.set(true));
    }

    #[cfg(test)]
    pub(crate) fn fail_next_no_spawn_directory_sync(&self) {
        FAIL_NEXT_NO_SPAWN_DIRECTORY_SYNC.with(|flag| flag.set(true));
    }

    fn commit(&mut self, next: Snapshot) -> Result<(), ResourceError> {
        if self.poisoned {
            return Err(ResourceError::Storage);
        }
        let result = (|| {
            #[cfg(test)]
            if next.guards().next().is_some()
                && FAIL_NEXT_GUARD_DEBT.with(|flag| flag.replace(false))
            {
                return Err(ResourceError::Storage);
            }
            #[cfg(test)]
            if next.resources.iter().any(|r| r.mount_settled)
                && FAIL_NEXT_MOUNT_SETTLEMENT.with(|flag| flag.replace(false))
            {
                return Err(ResourceError::Storage);
            }
            #[cfg(test)]
            if next
                .resources
                .iter()
                .any(|r| r.mount_claim().is_some() && r.local_reaped)
                && FAIL_NEXT_STARTUP_CLOSURE.with(|flag| flag.replace(false))
            {
                return Err(ResourceError::Storage);
            }
            let bytes = serde_json::to_vec(&next).map_err(|_| ResourceError::Invalid)?;
            if bytes.len() > MAX_BYTES {
                return Err(ResourceError::Invalid);
            }
            let mut tmp = tempfile::NamedTempFile::new_in(&self.directory)?;
            check_file(tmp.as_file())?;
            tmp.write_all(&bytes)?;
            tmp.as_file().sync_all()?;
            tmp.persist(self.directory.join("resources.json"))
                .map_err(|_| ResourceError::Storage)?;
            #[cfg(test)]
            if next
                .resources
                .iter()
                .any(|r| r.not_spawned && r.removed && !r.mount_settled)
                && FAIL_NEXT_NO_SPAWN_DIRECTORY_SYNC.with(|flag| flag.replace(false))
            {
                return Err(ResourceError::Storage);
            }
            self.directory_file.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result?;
        self.snapshot = next;
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_GUARD_DEBT:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    static FAIL_NEXT_MOUNT_SETTLEMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_NEXT_STARTUP_CLOSURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_NEXT_NO_SPAWN_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> (tempfile::TempDir, ResourceManifest, Resource) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        let spec = ProbeSpec {
            image: format!("sha256:{}", "a".repeat(64)),
            uid: 1000,
            gid: 1000,
            operation: ProbeKind::Account,
            program_digest: "b".repeat(64),
        };
        let name = format!("pithos-probe-{}", "c".repeat(32));
        let resource = Resource {
            request_id: "request-1".into(),
            digest: spec.digest().unwrap(),
            selection: "d".repeat(64),
            daemon_id: "daemon-one".into(),
            labels: Resource::labels("run-1", "request-1", &name),
            name,
            image: spec.image.clone(),
            spec,
            helper_mount_claim: None,
            observed_id: None,
            not_spawned: false,
            local_reaped: false,
            removed: false,
            removal_open: false,
            browser_stop_open: false,
            mount_settled: false,
            indeterminate: false,
            pi_exit: None,
            daemon_exit: None,
        };
        (dir, owner, resource)
    }

    #[test]
    fn version_three_guard_debts_require_explicit_unique_entries_and_preserve_v2_pi() {
        for mode in ["good", "missing", "duplicate", "mixed", "missing-pi"] {
            let (dir, mut owner, r) = fixture();
            let pi = PiGuardDebt {
                holder_claim: "a".repeat(64),
                request: r.request_id,
                name: r.name,
                selection: r.selection,
                daemon_id: r.daemon_id,
                settled: false,
            };
            owner.reserve_pi_guard(pi.clone()).unwrap();
            owner.settle_pi_guard(&pi).unwrap();
            let mut browser = pi.clone();
            browser.holder_claim = "b".repeat(64);
            browser.request = "browser".into();
            browser.name = format!("pithos-probe-{}", "e".repeat(32));
            owner.reserve_browser_guard(browser.clone()).unwrap();
            drop(owner);
            let path = dir.path().join("resources.json");
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(value["version"], 3);
            assert!(value.get("pi_guard").is_none());
            assert_eq!(value["guard_debts"].as_array().unwrap().len(), 2);
            match mode {
                "missing" => {
                    value.as_object_mut().unwrap().remove("guard_debts");
                }
                "duplicate" => {
                    let entries = value["guard_debts"].as_array_mut().unwrap();
                    entries[1] = entries[0].clone();
                }
                "missing-pi" => {
                    value["guard_debts"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|entry| entry["kind"] != "pi");
                }
                "mixed" => {
                    value["pi_guard"] = serde_json::to_value(&pi).unwrap();
                }
                _ => {}
            }
            fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let result = ResourceManifest::open(dir.path(), "run-1");
            if mode == "good" {
                let owner = result.unwrap();
                assert!(owner.pi_guard().unwrap().settled);
                assert_eq!(owner.browser_guard(), Some(&browser));
                assert!(!owner.is_settled());
            } else {
                assert!(result.is_err(), "{mode}");
            }
        }
    }
    #[test]
    fn browser_and_pi_guard_debts_remain_separate_across_reopen_and_settlement() {
        let (dir, mut owner, mut browser) = fixture();
        let browser_debt = PiGuardDebt {
            holder_claim: "b".repeat(64),
            request: browser.request_id.clone(),
            name: browser.name.clone(),
            selection: browser.selection.clone(),
            daemon_id: browser.daemon_id.clone(),
            settled: false,
        };
        browser.spec.operation = ProbeKind::Browser {
            network: format!("pithos-probe-{}", "a".repeat(32)),
            server_source: "/fixture/server.json".into(),
            viewer: false,
            holder: Some("c".repeat(64)),
            guard_claim: Some(browser_debt.holder_claim.clone()),
        };
        browser.helper_mount_claim = Some("d".repeat(64));
        browser.digest = browser.spec.digest().unwrap();
        owner.reserve_browser_guard(browser_debt.clone()).unwrap();
        assert!(owner.pi_guard().is_none());
        assert_eq!(owner.browser_guard(), Some(&browser_debt));
        assert!(!owner.is_settled_except_services());
        let pi_debt = PiGuardDebt {
            holder_claim: "e".repeat(64),
            request: "pi".into(),
            name: format!("pithos-probe-{}", "f".repeat(32)),
            selection: browser.selection.clone(),
            daemon_id: browser.daemon_id.clone(),
            settled: false,
        };
        assert!(
            owner
                .reserve_pi_guard_with_browser(pi_debt.clone(), &browser_debt)
                .is_err(),
            "debt alone does not prove a live service"
        );
        owner.begin(browser.clone()).unwrap();
        browser.observed_id = Some("1".repeat(64));
        browser.local_reaped = true;
        owner.update(browser.clone()).unwrap();
        assert!(
            owner.reserve_pi_guard(pi_debt.clone()).is_err(),
            "ordinary admission must not exempt an active browser"
        );
        let mut colliding = pi_debt.clone();
        colliding.holder_claim = browser_debt.holder_claim.clone();
        assert!(
            owner
                .reserve_pi_guard_with_browser(colliding, &browser_debt)
                .is_err()
        );
        let mut wrong_browser = browser_debt.clone();
        wrong_browser.daemon_id = "other-daemon".into();
        assert!(
            owner
                .reserve_pi_guard_with_browser(pi_debt.clone(), &wrong_browser)
                .is_err()
        );
        let mut wrong_pi = pi_debt.clone();
        wrong_pi.daemon_id = "other-daemon".into();
        assert!(
            owner
                .reserve_pi_guard_with_browser(wrong_pi, &browser_debt)
                .is_err(),
            "live browser siblings must use the same original engine"
        );
        owner
            .reserve_pi_guard_with_browser(pi_debt.clone(), &browser_debt)
            .unwrap();
        let mut swapped = browser.clone();
        if let ProbeKind::Browser { guard_claim, .. } = &mut swapped.spec.operation {
            *guard_claim = Some(pi_debt.holder_claim.clone());
        }
        swapped.digest = swapped.spec.digest().unwrap();
        assert!(owner.update(swapped).is_err());
        assert!(owner.settle_browser_guard(&pi_debt).is_err());
        assert!(!owner.is_settled());
        assert_eq!(owner.pi_guard(), Some(&pi_debt));
        drop(owner);
        // The separate Pi obligation has no resource/journal row yet.
        let path = dir.path().join("resources.json");
        let saved = fs::read(&path).unwrap();
        let mut missing: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        missing["guard_debts"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["kind"] != "pi");
        fs::write(&path, serde_json::to_vec(&missing).unwrap()).unwrap();
        assert!(ResourceManifest::open(dir.path(), "run-1").is_err());
        fs::write(&path, saved).unwrap();
        let mut owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(owner.pi_guard(), Some(&pi_debt));
        assert_eq!(owner.browser_guard(), Some(&browser_debt));
        assert!(owner.settle_browser_guard(&browser_debt).is_err());
        owner.settle_pi_guard(&pi_debt).unwrap();
        assert!(!owner.is_settled());
        browser.removed = true;
        browser.mount_settled = true;
        owner.update(browser.clone()).unwrap();
        assert!(owner.finish(&browser.request_id, State::Succeeded).is_err());
        owner.settle_browser_guard(&browser_debt).unwrap();
        owner.finish(&browser.request_id, State::Succeeded).unwrap();
        assert!(owner.is_settled());
    }
    #[test]
    fn app_pre_parent_debt_cannot_be_lost_or_settled_by_an_earlier_lifetime() {
        let (dir, mut owner, r) = fixture();
        let first = PiGuardDebt {
            holder_claim: "a".repeat(64),
            request: "app-one".into(),
            name: format!("pithos-probe-{}", "a".repeat(32)),
            selection: r.selection.clone(),
            daemon_id: r.daemon_id.clone(),
            settled: false,
        };
        owner
            .reserve_guard(GuardParentKind::App, first.clone(), None)
            .unwrap();
        assert!(owner.has_unsettled_app_guard());
        let second = PiGuardDebt {
            holder_claim: "b".repeat(64),
            request: "app-two".into(),
            name: format!("pithos-probe-{}", "b".repeat(32)),
            ..first.clone()
        };
        assert!(
            owner
                .reserve_guard(GuardParentKind::App, second.clone(), None)
                .is_err()
        );
        owner.settle_guard(GuardParentKind::App, &first).unwrap();
        for mode in ["claim", "request", "name"] {
            let mut wrong = second.clone();
            match mode {
                "claim" => wrong.holder_claim = first.holder_claim.clone(),
                "request" => wrong.request = first.request.clone(),
                _ => wrong.name = first.name.clone(),
            };
            assert!(
                owner
                    .reserve_guard(GuardParentKind::App, wrong, None)
                    .is_err()
            );
        }
        owner
            .reserve_guard(GuardParentKind::App, second.clone(), None)
            .unwrap();
        assert!(owner.has_unsettled_app_guard());
        owner.settle_guard(GuardParentKind::App, &first).unwrap();
        assert!(
            !owner
                .guard_for_claim(&second.holder_claim)
                .unwrap()
                .1
                .settled
        );
        assert!(owner.settle_guard(GuardParentKind::Pi, &second).is_err());
        assert!(owner.resources().is_empty() && owner.records().is_empty());
        drop(owner);
        let path = dir.path().join("resources.json");
        let saved = fs::read(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        for mode in [
            "lost-last",
            "lost-first",
            "missing-expected",
            "wrong-kind",
            "two-open-lifetimes",
            "old-schema",
        ] {
            let mut wrong = value.clone();
            match mode {
                "lost-last" => {
                    wrong["guard_debts"].as_array_mut().unwrap().pop();
                }
                "lost-first" => {
                    wrong["guard_debts"].as_array_mut().unwrap().remove(0);
                }
                "missing-expected" => {
                    wrong["guard_identities"].as_array_mut().unwrap().pop();
                }
                "wrong-kind" => wrong["guard_debts"][1]["kind"] = serde_json::json!("pi"),
                "two-open-lifetimes" => {
                    wrong["guard_debts"][0]["debt"]["settled"] = serde_json::json!(false)
                }
                _ => {
                    wrong["version"] = serde_json::json!(4);
                    wrong.as_object_mut().unwrap().remove("guard_identities");
                    wrong["guard_kinds"] = serde_json::json!(["app", "app"]);
                }
            }
            fs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
            assert!(
                ResourceManifest::open(dir.path(), "run-1").is_err(),
                "{mode}"
            );
        }
        fs::write(path, saved).unwrap();
        let mut owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert!(!owner.is_settled() && owner.has_unsettled_app_guard());
        owner.settle_guard(GuardParentKind::App, &second).unwrap();
        assert!(owner.is_settled() && !owner.has_unsettled_app_guard());
    }
    #[test]
    fn repeated_app_guard_debts_preserve_exact_history_across_schema_promotion_and_reopen() {
        for version in 1..=4 {
            let (dir, mut owner, template) = fixture();
            let mut prior = Vec::new();
            for (kind, tag) in [
                (GuardParentKind::Pi, 'd'),
                (GuardParentKind::Browser, 'e'),
                (GuardParentKind::Postgres, 'f'),
            ]
            .into_iter()
            .take(version - 1)
            {
                let debt = PiGuardDebt {
                    holder_claim: tag.to_string().repeat(64),
                    request: format!("previous-{tag}"),
                    name: format!("pithos-probe-{}", tag.to_string().repeat(32)),
                    selection: template.selection.clone(),
                    daemon_id: template.daemon_id.clone(),
                    settled: false,
                };
                owner.reserve_guard(kind, debt.clone(), None).unwrap();
                owner.settle_guard(kind, &debt).unwrap();
                prior.push((kind, debt));
            }
            assert_eq!(owner.snapshot.version, version as u32);
            let mut apps = Vec::new();
            for tag in ['a', 'b'] {
                let mut row = template.clone();
                row.request_id = format!("app-{tag}");
                row.name = format!("pithos-probe-{}", tag.to_string().repeat(32));
                row.labels = Resource::labels("run-1", &row.request_id, &row.name);
                let debt = PiGuardDebt {
                    holder_claim: tag.to_string().repeat(64),
                    request: row.request_id.clone(),
                    name: row.name.clone(),
                    selection: row.selection.clone(),
                    daemon_id: row.daemon_id.clone(),
                    settled: false,
                };
                let legacy = ProbeKind::App {
                    network: format!("pithos-probe-{}", "c".repeat(32)),
                    logical: "api".into(),
                    host: crate::broker::app::app_host("run-1", "api"),
                    holder: Some("9".repeat(64)),
                    guard_claim: None,
                };
                let wire = serde_json::to_value(&legacy).unwrap();
                assert!(wire.get("guard_claim").is_none());
                assert!(serde_json::from_value::<ProbeKind>(wire).unwrap() == legacy);
                row.spec.operation = legacy;
                if let ProbeKind::App { guard_claim, .. } = &mut row.spec.operation {
                    *guard_claim = Some(debt.holder_claim.clone());
                }
                row.helper_mount_claim = Some(if tag == 'a' {
                    "1".repeat(64)
                } else {
                    "2".repeat(64)
                });
                row.digest = row.spec.digest().unwrap();
                owner
                    .reserve_guard(GuardParentKind::App, debt.clone(), None)
                    .unwrap();
                assert_eq!(owner.snapshot.version, 5);
                assert_eq!(
                    owner.guard_for_claim(&debt.holder_claim),
                    Some((GuardParentKind::App, &debt))
                );
                assert!(
                    owner.guard(GuardParentKind::App).is_none(),
                    "kind-only lookup must not adopt a repeated App"
                );
                assert!(
                    owner
                        .reserve_guard(GuardParentKind::App, debt.clone(), None)
                        .is_err()
                );
                owner.begin(row.clone()).unwrap();
                row.observed_id = Some(if tag == 'a' {
                    "4".repeat(64)
                } else {
                    "5".repeat(64)
                });
                row.local_reaped = true;
                owner.update(row.clone()).unwrap();
                row.browser_stop_open = true;
                owner.update(row.clone()).unwrap();
                assert!(owner.settle_guard(GuardParentKind::App, &debt).is_err());
                row.removed = true;
                row.mount_settled = true;
                owner.update(row.clone()).unwrap();
                assert!(owner.finish(&row.request_id, State::Succeeded).is_err());
                owner.settle_guard(GuardParentKind::App, &debt).unwrap();
                owner.finish(&row.request_id, State::Succeeded).unwrap();
                apps.push(debt);
            }
            drop(owner);
            let path = dir.path().join("resources.json");
            let original = fs::read(&path).unwrap();
            let document: serde_json::Value = serde_json::from_slice(&original).unwrap();
            for mode in [
                "missing-entry",
                "swap",
                "duplicate",
                "downgrade",
                "missing-identities",
            ] {
                let mut wrong = document.clone();
                match mode {
                    "missing-entry" => {
                        wrong["guard_debts"].as_array_mut().unwrap().pop();
                    }
                    "swap" => {
                        let entries = wrong["guard_debts"].as_array_mut().unwrap();
                        let n = entries.len();
                        entries.swap(n - 1, n - 2);
                    }
                    "duplicate" => {
                        let entries = wrong["guard_debts"].as_array_mut().unwrap();
                        let n = entries.len();
                        entries[n - 1] = entries[n - 2].clone();
                    }
                    "downgrade" => wrong["version"] = serde_json::json!(4),
                    _ => {
                        wrong.as_object_mut().unwrap().remove("guard_identities");
                    }
                }
                fs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
                assert!(
                    ResourceManifest::open(dir.path(), "run-1").is_err(),
                    "{version} {mode}"
                );
            }
            fs::write(path, original).unwrap();
            let owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
            assert!(owner.is_settled());
            for (kind, debt) in prior
                .into_iter()
                .chain(apps.into_iter().map(|d| (GuardParentKind::App, d)))
            {
                let (recorded, actual) = owner.guard_for_claim(&debt.holder_claim).unwrap();
                assert_eq!(recorded, kind);
                assert!(actual.same_identity(&debt) && actual.settled);
            }
        }
    }
    #[test]
    fn postgres_guard_schema_preserves_all_expected_parent_entries() {
        let (dir, mut owner, resource) = fixture();
        let pg = PiGuardDebt {
            holder_claim: "a".repeat(64),
            request: "postgres".into(),
            name: format!("pithos-probe-{}", "a".repeat(32)),
            selection: resource.selection.clone(),
            daemon_id: resource.daemon_id.clone(),
            settled: false,
        };
        owner
            .reserve_guard(GuardParentKind::Postgres, pg.clone(), None)
            .unwrap();
        assert_eq!(owner.snapshot.version, 4);
        assert_eq!(owner.guard(GuardParentKind::Postgres), Some(&pg));
        for version in [1, 2, 3] {
            let mut old = owner.snapshot.clone();
            old.version = version;
            assert!(
                !old.valid_guards(),
                "Postgres debt must not be accepted in v{version}"
            );
        }
        owner.settle_guard(GuardParentKind::Postgres, &pg).unwrap();
        let browser = PiGuardDebt {
            holder_claim: "b".repeat(64),
            request: "browser".into(),
            name: format!("pithos-probe-{}", "b".repeat(32)),
            ..pg.clone()
        };
        owner
            .reserve_guard(GuardParentKind::Browser, browser.clone(), None)
            .unwrap();
        owner
            .settle_guard(GuardParentKind::Browser, &browser)
            .unwrap();
        let pi = PiGuardDebt {
            holder_claim: "c".repeat(64),
            request: "pi".into(),
            name: format!("pithos-probe-{}", "c".repeat(32)),
            ..pg.clone()
        };
        owner
            .reserve_guard(GuardParentKind::Pi, pi.clone(), None)
            .unwrap();
        assert_eq!(owner.snapshot.version, 4);
        drop(owner);
        let path = dir.path().join("resources.json");
        let saved = fs::read(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            value["guard_kinds"],
            serde_json::json!(["postgres", "browser", "pi"])
        );
        for mode in ["missing-pg", "missing-pi", "duplicate", "old-version"] {
            let mut wrong = value.clone();
            match mode {
                "missing-pg" => {
                    wrong["guard_debts"].as_array_mut().unwrap().remove(0);
                }
                "missing-pi" => {
                    wrong["guard_debts"].as_array_mut().unwrap().pop();
                }
                "duplicate" => {
                    wrong["guard_debts"][2] = wrong["guard_debts"][1].clone();
                    wrong["guard_kinds"][2] = wrong["guard_kinds"][1].clone();
                }
                _ => wrong["version"] = serde_json::json!(3),
            }
            fs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
            assert!(
                ResourceManifest::open(dir.path(), "run-1").is_err(),
                "{mode}"
            );
        }
        fs::write(&path, saved).unwrap();
        let mut owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(owner.guard(GuardParentKind::Pi), Some(&pi));
        assert!(owner.guard(GuardParentKind::Postgres).unwrap().settled);
        assert!(!owner.is_settled());
        owner.settle_guard(GuardParentKind::Pi, &pi).unwrap();
        assert!(owner.is_settled());
    }
    #[test]
    fn postgres_browser_and_pi_admission_require_the_exact_live_sibling_set() {
        let (dir, mut owner, mut pg) = fixture();
        let postgres = PiGuardDebt {
            holder_claim: "a".repeat(64),
            request: pg.request_id.clone(),
            name: pg.name.clone(),
            selection: pg.selection.clone(),
            daemon_id: pg.daemon_id.clone(),
            settled: false,
        };
        pg.spec.operation = ProbeKind::Postgres {
            network: format!("pithos-probe-{}", "d".repeat(32)),
            database: "fixture".into(),
            volumes: vec!["/var/lib/postgresql/data".into()],
            env_source: "/private/postgres.env".into(),
            max_connections: None,
            holder: Some("1".repeat(64)),
            guard_claim: Some(postgres.holder_claim.clone()),
        };
        pg.helper_mount_claim = Some("2".repeat(64));
        pg.digest = pg.spec.digest().unwrap();
        let mut browser_row = pg.clone();
        browser_row.request_id = "browser".into();
        browser_row.name = format!("pithos-probe-{}", "b".repeat(32));
        browser_row.labels = Resource::labels("run-1", &browser_row.request_id, &browser_row.name);
        let browser = PiGuardDebt {
            holder_claim: "b".repeat(64),
            request: browser_row.request_id.clone(),
            name: browser_row.name.clone(),
            ..postgres.clone()
        };
        browser_row.spec.operation = ProbeKind::Browser {
            network: format!("pithos-probe-{}", "d".repeat(32)),
            server_source: "/private/server.json".into(),
            viewer: false,
            holder: Some("3".repeat(64)),
            guard_claim: Some(browser.holder_claim.clone()),
        };
        browser_row.helper_mount_claim = Some("4".repeat(64));
        browser_row.digest = browser_row.spec.digest().unwrap();
        let pi = PiGuardDebt {
            holder_claim: "c".repeat(64),
            request: "pi".into(),
            name: format!("pithos-probe-{}", "e".repeat(32)),
            ..postgres.clone()
        };
        let pg_only = LiveServiceDebts {
            pi: None,
            postgres: Some(&postgres),
            browser: None,
        };
        let both = LiveServiceDebts {
            pi: None,
            postgres: Some(&postgres),
            browser: Some(&browser),
        };
        assert!(
            !owner.is_settled_except_services_with_siblings(pg_only),
            "cannot supply an absent debt"
        );
        owner
            .reserve_guard(GuardParentKind::Postgres, postgres.clone(), None)
            .unwrap();
        assert!(
            owner
                .reserve_guard_with_siblings(GuardParentKind::Browser, browser.clone(), pg_only)
                .is_err(),
            "pre-parent debt is not live"
        );
        owner.begin(pg.clone()).unwrap();
        pg.observed_id = Some("5".repeat(64));
        pg.local_reaped = true;
        owner.update(pg.clone()).unwrap();
        assert!(!owner.is_settled_except_services());
        assert!(owner.is_settled_except_services_with_siblings(pg_only));
        assert!(
            owner
                .reserve_guard_with_siblings(
                    GuardParentKind::Browser,
                    browser.clone(),
                    LiveServiceDebts {
                        pi: None,
                        postgres: None,
                        browser: Some(&postgres)
                    }
                )
                .is_err(),
            "typed debt must match"
        );
        owner
            .reserve_guard_with_siblings(GuardParentKind::Browser, browser.clone(), pg_only)
            .unwrap();
        assert!(!owner.is_settled_except_services_with_siblings(both));
        owner.begin(browser_row.clone()).unwrap();
        browser_row.observed_id = Some("6".repeat(64));
        browser_row.local_reaped = true;
        owner.update(browser_row.clone()).unwrap();
        assert!(!owner.is_settled_except_services());
        assert!(!owner.is_settled_except_services_with_siblings(pg_only));
        assert!(
            !owner.is_settled_except_services_with_siblings(LiveServiceDebts {
                pi: None,
                postgres: None,
                browser: Some(&browser)
            })
        );
        assert!(owner.is_settled_except_services_with_siblings(both));
        assert!(
            owner
                .check_guard_parent_with_siblings(
                    GuardParentKind::Pi,
                    &pi.request,
                    &pi.name,
                    &pi.selection,
                    &pi.daemon_id,
                    both
                )
                .is_ok()
        );
        let mut wrong = postgres.clone();
        wrong.daemon_id = "other-daemon".into();
        assert!(
            !owner.is_settled_except_services_with_siblings(LiveServiceDebts {
                pi: None,
                postgres: Some(&wrong),
                browser: Some(&browser)
            })
        );
        pg.browser_stop_open = true;
        owner.update(pg.clone()).unwrap();
        assert!(!owner.is_settled_except_services_with_siblings(both));
        assert!(
            owner
                .reserve_guard_with_siblings(GuardParentKind::Pi, pi.clone(), both)
                .is_err()
        );
        pg.removed = true;
        pg.mount_settled = true;
        owner.update(pg.clone()).unwrap();
        owner
            .settle_guard(GuardParentKind::Postgres, &postgres)
            .unwrap();
        owner.finish(&pg.request_id, State::Failed).unwrap();
        assert!(!owner.is_settled_except_services_with_siblings(both));
        owner
            .reserve_guard_with_siblings(
                GuardParentKind::Pi,
                pi.clone(),
                LiveServiceDebts {
                    pi: None,
                    postgres: None,
                    browser: Some(&browser),
                },
            )
            .unwrap();
        drop(owner);
        let owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(owner.guard(GuardParentKind::Pi), Some(&pi));
        assert!(!owner.is_settled_except_services());
    }
    #[test]
    fn postgres_claim_and_stop_are_separate_from_the_exact_guard_debt() {
        let (_dir, mut owner, mut pg) = fixture();
        let debt = PiGuardDebt {
            holder_claim: "b".repeat(64),
            request: pg.request_id.clone(),
            name: pg.name.clone(),
            selection: pg.selection.clone(),
            daemon_id: pg.daemon_id.clone(),
            settled: false,
        };
        pg.spec.operation = ProbeKind::Postgres {
            network: format!("pithos-probe-{}", "d".repeat(32)),
            database: "fixture".into(),
            volumes: vec!["/var/lib/postgresql/data".into()],
            env_source: "/private/postgres.env".into(),
            max_connections: None,
            holder: Some("c".repeat(64)),
            guard_claim: Some(debt.holder_claim.clone()),
        };
        pg.digest = pg.spec.digest().unwrap();
        pg.helper_mount_claim = Some("e".repeat(64));
        assert!(owner.begin(pg.clone()).is_err());
        owner
            .reserve_guard(GuardParentKind::Postgres, debt.clone(), None)
            .unwrap();
        let mut wrong = pg.clone();
        wrong.helper_mount_claim = None;
        assert!(owner.begin(wrong).is_err());
        let mut wrong = pg.clone();
        wrong.helper_mount_claim = Some(debt.holder_claim.clone());
        assert!(owner.begin(wrong).is_err());
        owner.begin(pg.clone()).unwrap();
        let mut wrong = pg.clone();
        wrong.browser_stop_open = true;
        assert!(owner.update(wrong).is_err());
        pg.local_reaped = true;
        pg.observed_id = Some("1".repeat(64));
        owner.update(pg.clone()).unwrap();
        pg.browser_stop_open = true;
        owner.update(pg.clone()).unwrap();
        let mut wrong = pg.clone();
        wrong.browser_stop_open = false;
        assert!(owner.update(wrong).is_err());
        assert!(
            owner
                .settle_guard(GuardParentKind::Postgres, &debt)
                .is_err()
        );
        pg.removed = true;
        pg.mount_settled = true;
        owner.update(pg.clone()).unwrap();
        assert!(owner.finish(&pg.request_id, State::Succeeded).is_err());
        owner
            .settle_guard(GuardParentKind::Postgres, &debt)
            .unwrap();
        owner.finish(&pg.request_id, State::Succeeded).unwrap();
        assert!(owner.is_settled());
    }
    #[test]
    fn browser_stop_barrier_requires_exact_closed_client_and_excludes_sibling_admission() {
        let (_dir, mut owner, mut browser) = fixture();
        let debt = PiGuardDebt {
            holder_claim: "b".repeat(64),
            request: browser.request_id.clone(),
            name: browser.name.clone(),
            selection: browser.selection.clone(),
            daemon_id: browser.daemon_id.clone(),
            settled: false,
        };
        browser.spec.operation = ProbeKind::Browser {
            network: format!("pithos-probe-{}", "d".repeat(32)),
            server_source: "/fixture/server.json".into(),
            viewer: false,
            holder: Some("c".repeat(64)),
            guard_claim: Some(debt.holder_claim.clone()),
        };
        browser.helper_mount_claim = Some("e".repeat(64));
        browser.digest = browser.spec.digest().unwrap();
        owner.reserve_browser_guard(debt.clone()).unwrap();
        owner.begin(browser.clone()).unwrap();
        let mut wrong = browser.clone();
        wrong.browser_stop_open = true;
        assert!(
            owner.update(wrong).is_err(),
            "no stop without an exact ID and local closure"
        );
        browser.observed_id = Some("1".repeat(64));
        browser.local_reaped = true;
        owner.update(browser.clone()).unwrap();
        assert!(owner.is_settled_except_services_with_browser(Some(&debt)));
        browser.browser_stop_open = true;
        owner.update(browser.clone()).unwrap();
        assert!(
            !owner.is_settled_except_services_with_browser(Some(&debt)),
            "stop attempt cannot count as live sibling"
        );
        let mut reset = browser.clone();
        reset.browser_stop_open = false;
        assert!(
            owner.update(reset).is_err(),
            "stop authority cannot be reopened"
        );
    }
    #[test]
    fn active_pi_guard_debt_precedes_consumer_and_blocks_release_and_replay() {
        let (dir, mut owner, resource) = fixture();
        let debt = PiGuardDebt {
            holder_claim: "f".repeat(64),
            request: resource.request_id.clone(),
            name: resource.name.clone(),
            selection: resource.selection.clone(),
            daemon_id: resource.daemon_id.clone(),
            settled: false,
        };
        owner.reserve_pi_guard(debt.clone()).unwrap();
        assert_eq!(owner.pi_guard(), Some(&debt));
        assert!(!owner.is_settled() && !owner.is_settled_except_services());
        assert!(owner.reserve_pi_guard(debt.clone()).is_err());
        assert!(owner.resources().is_empty() && owner.records().is_empty());
        drop(owner);
        let mut owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(owner.pi_guard(), Some(&debt));
        assert!(!owner.is_settled());
        let mut wrong = debt.clone();
        wrong.holder_claim = "e".repeat(64);
        assert!(owner.settle_pi_guard(&wrong).is_err());
        // Only the guard lifecycle owner supplies positive exact closure.
        owner.settle_pi_guard(&debt).unwrap();
        assert!(owner.pi_guard().unwrap().settled && owner.is_settled());
        assert!(owner.reserve_pi_guard(debt).is_err());
    }
    #[test]
    fn pre_parent_guard_snapshot_requires_its_original_journal_and_explicit_debt() {
        for mode in ["missing-debt", "missing-journal"] {
            let (dir, mut owner, r) = fixture();
            let debt = PiGuardDebt {
                holder_claim: "f".repeat(64),
                request: r.request_id,
                name: r.name,
                selection: r.selection,
                daemon_id: r.daemon_id,
                settled: false,
            };
            owner.reserve_pi_guard(debt).unwrap();
            drop(owner);
            if mode == "missing-debt" {
                let path = dir.path().join("resources.json");
                let mut v: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                v.as_object_mut().unwrap().remove("pi_guard");
                fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
            } else {
                for name in ["journal.json", "lease"] {
                    fs::remove_file(dir.path().join(name)).unwrap();
                }
            }
            assert!(ResourceManifest::open(dir.path(), "run-1").is_err());
            if mode == "missing-journal" {
                assert!(!dir.path().join("journal.json").exists());
                assert!(!dir.path().join("lease").exists());
            }
        }
    }
    #[test]
    fn missing_initialized_pre_parent_snapshot_does_not_erase_guard_debt() {
        let (dir, mut owner, r) = fixture();
        let debt = PiGuardDebt {
            holder_claim: "f".repeat(64),
            request: r.request_id,
            name: r.name,
            selection: r.selection,
            daemon_id: r.daemon_id,
            settled: false,
        };
        owner.reserve_pi_guard(debt).unwrap();
        drop(owner);
        fs::remove_file(dir.path().join("resources.json")).unwrap();
        assert!(ResourceManifest::open(dir.path(), "run-1").is_err());
        assert!(!dir.path().join("resources.json").exists());
    }
    #[test]
    fn managed_guarded_pi_requires_exact_parent_and_separate_guard_settlement() {
        let (dir, mut owner, mut resource) = fixture();
        let debt = PiGuardDebt {
            holder_claim: "f".repeat(64),
            request: resource.request_id.clone(),
            name: resource.name.clone(),
            selection: resource.selection.clone(),
            daemon_id: resource.daemon_id.clone(),
            settled: false,
        };
        let operation = serde_json::json!({"kind":"pi","home_volume":"pi-home","workspace":"/workspace","credential_source":"/credential","host_access":"offline","holder":"c".repeat(64),"mount_claim":"e".repeat(64),"guard_claim":debt.holder_claim});
        resource.spec.operation = serde_json::from_value(operation).unwrap();
        resource.digest = resource.spec.digest().unwrap();
        assert!(owner.begin(resource.clone()).is_err());
        owner.reserve_pi_guard(debt.clone()).unwrap();
        let mut wrong = resource.clone();
        wrong.daemon_id = "other".into();
        assert!(owner.begin(wrong).is_err());
        owner.begin(resource.clone()).unwrap();
        fs::rename(
            dir.path().join("journal.json"),
            dir.path().join("saved-journal.json"),
        )
        .unwrap();
        let refused = owner.verify_saved().is_err();
        fs::rename(
            dir.path().join("saved-journal.json"),
            dir.path().join("journal.json"),
        )
        .unwrap();
        assert!(refused, "cached Running is not durable evidence");
        assert!(owner.settle_pi_guard(&debt).is_err());
        resource.not_spawned = true;
        resource.local_reaped = true;
        resource.removed = true;
        owner.update(resource.clone()).unwrap();
        assert!(owner.settle_pi_guard(&debt).is_err());
        resource.mount_settled = true;
        owner.update(resource.clone()).unwrap();
        assert!(owner.finish(&resource.request_id, State::Failed).is_err());
        assert!(!owner.is_settled());
        drop(owner);
        let mut owner = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(owner.pi_guard(), Some(&debt));
        owner.settle_pi_guard(&debt).unwrap();
        owner.finish(&resource.request_id, State::Failed).unwrap();
        assert!(owner.is_settled());
        let mut rewritten = resource.clone();
        rewritten.not_spawned = false;
        rewritten.observed_id = Some("d".repeat(64));
        assert!(
            owner.update(rewritten).is_err(),
            "settled no-spawn cannot acquire an observed container ID"
        );
        assert!(owner.begin(resource).is_err());
    }
    #[test]
    fn legacy_symbolic_and_invalid_pi_gateway_specs_cannot_authorize_reconciliation() {
        let base = serde_json::json!({
            "kind": "pi", "home_volume": "pi-home", "workspace": "/workspace",
            "credential_source": "/credential", "host_access": "linux-host-gateway"
        });
        let legacy: ProbeKind = serde_json::from_value(base.clone()).unwrap();
        assert!(
            !legacy.valid(),
            "legacy symbolic host-gateway has no owned literal"
        );
        for gateway in [
            "host-gateway",
            "0.0.0.0",
            "127.0.0.1",
            "10.01.2.3",
            "10.2.3.4:80",
        ] {
            let mut value = base.clone();
            value["gateway"] = gateway.into();
            let spec: ProbeKind = serde_json::from_value(value).unwrap();
            assert!(!spec.valid(), "invalid gateway {gateway}");
        }
        let mut value = base;
        value["gateway"] = "10.2.3.4".into();
        assert!(serde_json::from_value::<ProbeKind>(value).unwrap().valid());
    }

    #[test]
    fn pi_intent_can_record_an_approved_linked_or_direct_primary_git_mount() {
        let base = serde_json::json!({"kind":"pi", "home_volume":"pi-home", "workspace":"/src/api-a",
            "credential_source":"/run-credential/client.json", "host_access":"offline"});
        let ordinary: ProbeKind = serde_json::from_value(base.clone()).unwrap();
        assert!(ordinary.valid());
        assert_eq!(serde_json::to_value(ordinary).unwrap(), base);
        for (common, expected) in [
            ("/src/api/.git", true),
            ("/src/api", false),
            ("/src/api-a/.git", true),
            ("/src/api-a/submodule/.git", false),
            ("/opt/pi-npm/.git", false),
        ] {
            let mut value = base.clone();
            value["shared_git"] = common.into();
            value["mount_claim"] = "a".repeat(64).into();
            let spec: ProbeKind = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(spec.valid(), expected, "{common}");
            assert_eq!(serde_json::to_value(spec).unwrap(), value);
        }
    }

    #[test]
    fn active_pi_intent_records_the_exact_admission_claim() {
        let ordinary = serde_json::json!({"kind":"pi", "home_volume":"pi-home", "workspace":"/src/api-a",
            "credential_source":"/run-credential/client.json", "host_access":"offline"});
        let mut active = ordinary.clone();
        active["mount_claim"] = "b".repeat(64).into();
        let spec: ProbeKind = serde_json::from_value(active.clone()).unwrap();
        assert!(spec.valid());
        assert_eq!(serde_json::to_value(spec).unwrap(), active);
        for invalid in ["", "a", "G", &"B".repeat(64)] {
            active["mount_claim"] = invalid.into();
            let spec: ProbeKind = serde_json::from_value(active.clone()).unwrap();
            assert!(!spec.valid());
        }
        let mut unassociated = ordinary;
        unassociated["shared_git"] = "/src/api/.git".into();
        let spec: ProbeKind = serde_json::from_value(unassociated).unwrap();
        assert!(!spec.valid());
    }

    #[test]
    fn active_fixed_probe_has_an_immutable_separate_mount_claim() {
        let (dir, mut owner, resource) = fixture();
        let spec = resource.spec.clone();
        let mut value = serde_json::to_value(resource).unwrap();
        value["helper_mount_claim"] = "a".repeat(64).into();
        let mut resource: Resource = serde_json::from_value(value).unwrap();
        assert_eq!(resource.mount_claim(), Some("a".repeat(64).as_str()));
        assert_eq!(resource.digest, spec.digest().unwrap());
        owner.begin(resource.clone()).unwrap();
        assert!(owner.known(&resource.request_id, &spec).unwrap());
        resource.not_spawned = true;
        resource.local_reaped = true;
        resource.removed = true;
        owner.update(resource.clone()).unwrap();
        assert!(!owner.is_settled());
        let mut replacement = serde_json::to_value(&resource).unwrap();
        replacement["helper_mount_claim"] = "b".repeat(64).into();
        assert!(
            owner
                .update(serde_json::from_value(replacement).unwrap())
                .is_err()
        );
        drop(owner);
        let mut reopened = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(
            reopened.resources()[0].mount_claim(),
            resource.mount_claim()
        );
        resource.mount_settled = true;
        reopened.update(resource.clone()).unwrap();
        reopened
            .finish(&resource.request_id, State::Failed)
            .unwrap();
        assert!(reopened.is_settled());
    }

    #[test]
    fn fixed_probe_removal_attempt_requires_closed_exact_id_and_is_monotonic() {
        let (dir, mut owner, mut resource) = fixture();
        resource.helper_mount_claim = Some("a".repeat(64));
        owner.begin(resource.clone()).unwrap();
        let removal_open = |r: &Resource, open: bool| {
            let mut value = serde_json::to_value(r).unwrap();
            value["removal_open"] = open.into();
            serde_json::from_value::<Resource>(value).unwrap()
        };
        assert!(owner.update(removal_open(&resource, true)).is_err());
        resource.observed_id = Some("d".repeat(64));
        owner.update(resource.clone()).unwrap();
        assert!(owner.update(removal_open(&resource, true)).is_err());
        resource.local_reaped = true;
        let mut open = removal_open(&resource, true);
        owner.update(open.clone()).unwrap();
        assert!(owner.update(removal_open(&open, false)).is_err());
        open.local_reaped = false;
        assert!(owner.update(open).is_err());
        drop(owner);
        let reopened = ResourceManifest::open(dir.path(), "run-1").unwrap();
        assert_eq!(
            serde_json::to_value(&reopened.resources()[0]).unwrap()["removal_open"],
            true
        );
        assert!(!reopened.is_settled());
    }

    #[test]
    fn old_symbolic_pi_manifest_retains_evidence_without_adoption() {
        let (dir, mut owner, mut resource) = fixture();
        resource.spec.operation = ProbeKind::Pi {
            home_volume: "pi-home".into(),
            workspace: "/workspace".into(),
            shared_git: None,
            mount_claim: None,
            guard_claim: None,
            credential_source: "/credential".into(),
            host_access: PiHostAccess::LinuxHostGateway,
            gateway: None,
            network: None,
            browser: None,
            extension_source: None,
            extensions_list_source: None,
            env_source: None,
            web_search_source: None,
            holder: None,
        };
        resource.digest = resource.spec.digest().unwrap();
        // Reproduce a durable legacy Pi intent with a matching old digest.
        owner.begin(resource).unwrap();
        drop(owner);
        let path = dir.path().join("resources.json");
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            ResourceManifest::open(dir.path(), "run-1"),
            Err(ResourceError::Invalid)
        ));
        assert_eq!(fs::read(path).unwrap(), before, "no implicit migration");
    }

    #[test]
    fn corrupted_relations_never_grant_cleanup_authority() {
        let mut accepted = Vec::new();
        for case in [
            "success-live",
            "failed-live",
            "indeterminate-without-flag",
            "success-uncertain",
            "duplicate-id",
            "daemon-space",
            "queued-observed",
            "wrong-label",
            "wrong-digest",
            "missing-resource",
            "removed-without-id",
        ] {
            let (dir, mut owner, mut r) = fixture();
            owner.begin(r.clone()).unwrap();
            r.local_reaped = true;
            r.observed_id = Some("e".repeat(64));
            r.removed = true;
            owner.update(r.clone()).unwrap();
            owner.finish(&r.request_id, State::Succeeded).unwrap();
            let mut snapshot = serde_json::to_value(&owner.snapshot).unwrap();
            let mut journal: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.path().join("journal.json")).unwrap())
                    .unwrap();
            match case {
                "success-live" => snapshot["resources"][0]["removed"] = false.into(),
                "failed-live" => {
                    journal["records"][0]["state"] = "failed".into();
                    snapshot["resources"][0]["removed"] = false.into();
                }
                "indeterminate-without-flag" => {
                    journal["records"][0]["state"] = "indeterminate".into()
                }
                "success-uncertain" => snapshot["resources"][0]["indeterminate"] = true.into(),
                "daemon-space" => snapshot["resources"][0]["daemon_id"] = "daemon one".into(),
                "queued-observed" => journal["records"][0]["state"] = "queued".into(),
                "wrong-label" => {
                    snapshot["resources"][0]["labels"]["io.pithos.probe.run"] = "other".into()
                }
                "wrong-digest" => snapshot["resources"][0]["digest"] = "f".repeat(64).into(),
                "missing-resource" => snapshot["resources"] = serde_json::json!([]),
                "removed-without-id" => {
                    snapshot["resources"][0]["observed_id"] = serde_json::Value::Null
                }
                "duplicate-id" => {
                    let mut other = snapshot["resources"][0].clone();
                    let name = format!("pithos-probe-{}", "f".repeat(32));
                    other["request_id"] = "request-2".into();
                    other["name"] = name.clone().into();
                    other["labels"] =
                        serde_json::to_value(Resource::labels("run-1", "request-2", &name))
                            .unwrap();
                    snapshot["resources"].as_array_mut().unwrap().push(other);
                    let mut other = journal["records"][0].clone();
                    other["request_id"] = "request-2".into();
                    journal["records"].as_array_mut().unwrap().push(other);
                }
                _ => unreachable!(),
            }
            drop(owner);
            fs::write(
                dir.path().join("resources.json"),
                serde_json::to_vec(&snapshot).unwrap(),
            )
            .unwrap();
            fs::write(
                dir.path().join("journal.json"),
                serde_json::to_vec(&journal).unwrap(),
            )
            .unwrap();
            if ResourceManifest::open(dir.path(), "run-1").is_ok() {
                accepted.push(case);
            }
        }
        assert!(
            accepted.is_empty(),
            "accepted corrupted relations: {accepted:?}"
        );
    }

    #[test]
    fn credential_manifest_paths_must_be_unambiguous_absolute_files() {
        let mut accepted = Vec::new();
        for source in [
            "/",
            "/tmp/../client.json",
            "/tmp/./client.json",
            "/tmp//client.json",
            "/tmp/client.json/",
            "relative",
            "/tmp/control\n",
        ] {
            let (dir, mut owner, mut r) = fixture();
            r.spec.operation = ProbeKind::Credential {
                source: source.into(),
            };
            r.digest = r.spec.digest().unwrap();
            owner.begin(r).unwrap();
            drop(owner);
            if ResourceManifest::open(dir.path(), "run-1").is_ok() {
                accepted.push(source);
            }
        }
        assert!(accepted.is_empty(), "accepted unsafe sources: {accepted:?}");
    }

    #[test]
    fn journal_publication_error_never_reports_settled_from_stale_cache() {
        let (dir, mut owner, r) = fixture();
        fs::rename(
            dir.path().join("journal.json"),
            dir.path().join("saved-journal"),
        )
        .unwrap();
        fs::create_dir(dir.path().join("journal.json")).unwrap();
        assert!(owner.begin(r).is_err());
        assert!(
            !owner.is_settled(),
            "unknown durable intent was called settled"
        );
    }
}
