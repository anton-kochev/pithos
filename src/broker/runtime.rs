//! Connected owner for one broker endpoint run.
//!
//! This module composes the existing lease, durable resource manifest, managed
//! Docker adapter, credential, status sockets, and interactive Pi child. It does
//! not choose the workspace broker endpoint, install signal handlers, exit the
//! process, or enable the production broker gate. Callers own any [`crate::lifecycle::SignalGuard`] and
//! must keep it installed until this owner reaches a terminal state.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod apps;

use super::{
    api::{ApiConnection, ApiPoll, ApiRequest},
    browser::BrowserFiles,
    credential::RunCredential,
    extension::{ExtensionFile, ExtensionsList},
    grant::{Action, HostGrant},
    pi_env::PiEnvFile,
    postgres::PostgresFiles,
    resources::ResourceManifest,
    status::{Phase, Snapshot},
    transport::{BrokerEndpoint, HostAccess},
};
use crate::{
    browser::BrowserMode,
    docker::{
        BrowserInputs, HomeLease, HostIdentity, ImmutableImageId, ManagedDocker, PiBrowser,
        PiInputs, PreflightChildState, RunNetwork, VolumeName,
    },
    lifecycle::{
        InteractiveChild, InteractiveLimits, InteractivePoll, InteractiveReport, Outcome, Shutdown,
        ShutdownReason, StopReason,
    },
    web_search::{self, WebConfig, WebSession},
};
use std::{io, net::SocketAddr, os::unix::process::ExitStatusExt, path::PathBuf, time::Duration};

const MAX_STATUS_CONNECTIONS: usize = 8;
pub(super) const ACCOUNT_REQUEST: &str = "runtime-account-v1";
pub(super) const HOME_REQUEST: &str = "runtime-home-v1";
pub(super) const PROVISION_REQUEST: &str = "runtime-provision-v1";
pub(super) const CREDENTIAL_REQUEST: &str = "runtime-credential-v1";
pub(super) const PI_REQUEST: &str = "runtime-pi-v1";
const NETWORK_REQUEST: &str = "runtime-network-v1";
const BROWSER_REQUEST: &str = "runtime-browser-v1";
const POSTGRES_REQUEST: &str = "runtime-postgres-v1";

/// The configured mode and, for headless, the host-built Chromium image.
pub struct RuntimeBrowser {
    pub image: Option<ImmutableImageId>,
    pub mode: BrowserMode,
}

/// A startup step, reported before it begins. Some take minutes (a first
/// image build or pull), so the CLI prints each one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartStep {
    PiImage,
    BrowserImage,
    PostgresImage,
    /// A notice, not a step: a dead run's leftover home lock was cleared.
    ClearedHomeLock,
    Home,
    Network,
    Postgres,
    Browser,
    Pi,
}

/// The run's database, started on the run network before Pi.
pub struct RuntimePostgres {
    pub image: crate::docker::PostgresImage,
    pub database: String,
    /// The project's `postgres.max_connections`, if any.
    pub max_connections: Option<u32>,
}

/// Trusted, host-owned selections for one run. None are read from project input.
pub struct RuntimeSetup {
    pub executable: PathBuf,
    pub socket: PathBuf,
    pub config: PathBuf,
    pub run_directory: PathBuf,
    pub manifest_directory: PathBuf,
    pub lease_root: PathBuf,
    pub run_id: String,
    pub volume: VolumeName,
    pub image: ImmutableImageId,
    pub identity: HostIdentity,
    pub workspace: PathBuf,
    pub command: Vec<String>,
    pub interactive_limits: InteractiveLimits,
    /// Browser-enabled runs start the sidecar on an owned run network.
    pub browser: Option<RuntimeBrowser>,
    /// Private staging root for app builds. `None` refuses app builds.
    pub stage_root: Option<PathBuf>,
    /// The `pi.extensions` manifest, when the project declares any.
    pub extensions: Option<String>,
    /// Workspace runs only: a database next to Pi.
    pub postgres: Option<RuntimePostgres>,
    /// The project's `env` block, filled from the database when it names one.
    pub env: Option<crate::config::EnvConfig>,
    /// The project's `host_access` ports: host TCP ports Pi and its apps may
    /// reach past the host guard.
    pub host_ports: std::collections::BTreeSet<u16>,
}

// Entry preparation is still sealed. It owns the exact derived setup and
// generation-owned finite fixture, without creating a runtime or admitting a
// client. Live checks and finite-consumer closure must precede that transition.
#[cfg(test)]
pub(crate) struct PreparedFixedRuntimeEntry {
    prepared: crate::docker::PreparedManagedDocker,
    setup: RuntimeSetup,
    endpoint: Option<BrokerEndpoint>,
    _fixture: crate::docker::GeneratedInfoFixture,
}
#[cfg(test)]
impl PreparedFixedRuntimeEntry {
    pub(crate) fn setup(&self) -> &RuntimeSetup {
        &self.setup
    }
    pub(crate) fn finish_without_dispatch(
        &mut self,
    ) -> Result<
        crate::worktree_trust::admission::SettlementOutcome,
        crate::worktree_trust::admission::SettlementError,
    > {
        drop(self.endpoint.take());
        self.prepared.finish_barrier_without_dispatch()
    }
}
#[cfg(test)]
pub(crate) struct PreparedFixedRuntimeFailure {
    pub(crate) prepared: Box<crate::docker::PreparedManagedDocker>,
    pub(crate) fixture: Box<crate::docker::GeneratedInfoFixture>,
    pub(crate) error: crate::docker::PreflightError,
}

/// Runtime lifecycle. `Ready` means the managed Pi was durably launched and is
/// owned; it is not application or network readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimePhase {
    Preparing,
    Ready,
    Stopping,
    RecoveryRequired,
    Complete,
}

/// Result of one event-loop or cleanup step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimePoll {
    Running,
    RecoveryRequired,
    Complete,
}

/// Redacted runtime diagnostics. The owner is retained separately on build
/// failures once durable home-use evidence may exist.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("runtime requires explicit status approval")]
    Grant,
    #[error("runtime requires a valid caller-owned broker endpoint")]
    Listener,
    #[error("runtime home lease unavailable; retain existing evidence")]
    Lease,
    #[error("the Pi home volume is in use by another pithos run")]
    HomeBusy,
    #[error(
        "the Pi home volume is still mounted by a container (see `docker ps -a --filter volume=<pithos-home volume>`); stop it and retry"
    )]
    HomeMounted,
    #[error("runtime Docker selection unavailable")]
    Docker,
    #[error("runtime resource manifest unavailable; retain evidence")]
    Manifest,
    #[error("runtime resource reconciliation failed; retain evidence")]
    Reconcile,
    #[error("runtime credential unavailable; retain evidence")]
    Credential,
    #[error("runtime interactive owner unavailable")]
    Interactive,
    #[error("{0}; retain evidence")]
    Admission(Box<AdmissionFailure>),
    #[error("runtime status listener or connection failed")]
    Status,
    #[error("runtime is not in the required lifecycle state")]
    State,
    #[error("runtime cleanup requires recovery")]
    Cleanup,
}

/// The admission or launch step that failed, named for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AdmissionStep {
    #[error("home volume setup")]
    Provision,
    #[error("home volume preflight")]
    Preflight,
    #[error("image account check")]
    Account,
    #[error("home check")]
    Home,
    #[error("credential check")]
    Credential,
    #[error("run network creation")]
    Network,
    #[error("Postgres file setup")]
    PostgresFiles,
    #[error("Postgres start")]
    Postgres,
    #[error("Pi environment file setup")]
    PiEnv,
    #[error("browser file setup")]
    BrowserFiles,
    #[error("browser start")]
    Browser,
    #[error("app tools setup")]
    Extension,
    #[error("extensions list setup")]
    ExtensionsList,
    #[error("Pi start")]
    Pi,
}

/// Boxed so the common unit-only [`RuntimeError`] stays small.
#[derive(Debug, thiserror::Error)]
#[error("{step} failed: {cause}")]
pub struct AdmissionFailure {
    pub step: AdmissionStep,
    pub cause: String,
}

/// Keeps a step's typed error; those messages are static and path-free.
fn failed<E: std::fmt::Display>(step: AdmissionStep) -> impl FnOnce(E) -> RuntimeError {
    move |error| {
        RuntimeError::Admission(Box::new(AdmissionFailure {
            step,
            cause: error.to_string(),
        }))
    }
}

/// Keeps only the kind: an I/O message could carry a host path.
fn io_failed(step: AdmissionStep) -> impl FnOnce(io::Error) -> RuntimeError {
    move |error| {
        RuntimeError::Admission(Box::new(AdmissionFailure {
            step,
            cause: error.kind().to_string(),
        }))
    }
}

/// A construction error retaining the supplied Docker owner before a lease, or
/// the complete recovery owner after one. Dropping either does not reap children
/// or remove durable evidence.
pub struct RuntimeBuildFailure {
    pub error: RuntimeError,
    pub recovery: Option<Box<BrokerRuntime>>,
    /// Supplied adapter returned on failures before the home lease exists.
    pub prelease_docker: Option<Box<ManagedDocker>>,
}

impl std::fmt::Debug for RuntimeBuildFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeBuildFailure")
            .field("error", &self.error)
            .field("has_recovery", &self.recovery.is_some())
            .field("has_prelease_docker", &self.prelease_docker.is_some())
            .finish()
    }
}

impl std::fmt::Display for RuntimeBuildFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for RuntimeBuildFailure {}

/// All local and durable owners for one connected broker run.
///
/// Drop has ordinary field-drop behavior only: it never unlinks the credential,
/// finishes the home lease, reconciles Docker, or claims child settlement.
pub struct BrokerRuntime {
    address: SocketAddr,
    advertised_authority: String,
    host_access: HostAccess,
    grant: HostGrant,
    endpoint: Option<BrokerEndpoint>,
    connections: Vec<ApiConnection>,
    network: Option<RunNetwork>,
    apps: apps::AppRegistry,
    shutdown: Shutdown,
    docker: Option<ManagedDocker>,
    manifest: Option<ResourceManifest>,
    credential: Option<RunCredential>,
    credential_cleaned: bool,
    browser_files: Option<BrowserFiles>,
    browser_files_cleaned: bool,
    extension: Option<ExtensionFile>,
    extension_cleaned: bool,
    extensions_list: Option<ExtensionsList>,
    extensions_list_cleaned: bool,
    postgres_files: Option<PostgresFiles>,
    postgres_files_cleaned: bool,
    pi_env: Option<PiEnvFile>,
    pi_env_cleaned: bool,
    web_config: Option<WebConfig>,
    web_search: Option<WebSession>,
    /// Host mode's Chrome and bridge, closed before cleanup reconciles.
    host_browser: Option<crate::browser::host::HostBrowser>,
    lease: Option<RuntimeLease>,
    home_debt_cleared: usize,
    child: Option<InteractiveChild>,
    pending_pi_report: Option<InteractiveReport>,
    pending_terminal_exit_code: Option<u8>,
    recorded_terminal_exit_code: Option<u8>,
    pi_admitted: bool,
    // Sticky fault distinct from an ordinary requested stop. A cooperating
    // Pi client may exit zero when its guard disappears.
    pi_guard_fault: bool,
    setup: RuntimeInputs,
    phase: RuntimePhase,
    cleanup_reconcile_attempted: bool,
    #[cfg(test)]
    active_home_cleanup_confirmed: bool,
    #[cfg(test)]
    active_home_fault: bool,
    #[cfg(test)]
    fixture_before_pi_report: Option<Box<dyn FnOnce()>>,
}

enum RuntimeLease {
    Legacy(HomeLease),
    // Only prepared generated fixtures can currently enter this lane.
    #[cfg(test)]
    Active(Box<super::resources::managed_home::ManagedHome>),
}

struct RuntimeInputs {
    manifest_directory: PathBuf,
    run_directory: PathBuf,
    stage_root: Option<PathBuf>,
    extensions: Option<String>,
    postgres: Option<RuntimePostgres>,
    env: Option<crate::config::EnvConfig>,
    browser: Option<RuntimeBrowser>,
    run_id: String,
    volume: VolumeName,
    image: ImmutableImageId,
    identity: HostIdentity,
    workspace: PathBuf,
    command: Vec<String>,
}

impl BrokerRuntime {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn guarded_poll_fixture(
        root: &std::path::Path,
        docker: ManagedDocker,
        manifest: ResourceManifest,
        credential: RunCredential,
        child: InteractiveChild,
        image: ImmutableImageId,
        postgres_files: Option<PostgresFiles>,
        endpoint: Option<BrokerEndpoint>,
    ) -> Self {
        // Earlier setup is supplied by the isolated managed guard fixture.
        // Exercise the real ready-loop/cleanup/terminal publication only;
        // this scratch lease does not qualify active home admission.
        let volume = VolumeName::new("pi-home").unwrap();
        let lease = HomeLease::broker(&root.join("runtime-test-lease"), &volume).unwrap();
        let identity = HostIdentity::effective().unwrap();
        let shutdown = docker.shutdown_token();
        let (address, advertised_authority, host_access) = if let Some(endpoint) = &endpoint {
            endpoint.set_nonblocking().unwrap();
            (
                endpoint.local_addr(),
                endpoint.advertised_authority().to_owned(),
                endpoint.host_access(),
            )
        } else {
            (
                "127.0.0.1:1234".parse().unwrap(),
                "127.0.0.1:1234".into(),
                HostAccess::Offline,
            )
        };
        let setup = RuntimeInputs {
            manifest_directory: manifest.directory().to_owned(),
            run_directory: root.to_owned(),
            stage_root: None,
            extensions: None,
            postgres: None,
            env: None,
            browser: None,
            run_id: manifest.run_id().into(),
            volume,
            image,
            identity,
            workspace: root.join("workspace"),
            command: vec!["pi".into()],
        };
        Self {
            address,
            advertised_authority,
            host_access,
            grant: HostGrant::managed_pi_run(),
            endpoint,
            connections: vec![],
            network: None,
            apps: apps::AppRegistry::default(),
            shutdown,
            docker: Some(docker),
            manifest: Some(manifest),
            credential: Some(credential),
            credential_cleaned: false,
            browser_files: None,
            browser_files_cleaned: true,
            extension: None,
            extension_cleaned: true,
            extensions_list: None,
            extensions_list_cleaned: true,
            postgres_files_cleaned: postgres_files.is_none(),
            postgres_files,
            pi_env: None,
            pi_env_cleaned: true,
            web_config: None,
            web_search: None,
            host_browser: None,
            lease: Some(RuntimeLease::Legacy(lease)),
            home_debt_cleared: 0,
            child: Some(child),
            pending_pi_report: None,
            pending_terminal_exit_code: None,
            recorded_terminal_exit_code: None,
            pi_admitted: true,
            pi_guard_fault: false,
            setup,
            phase: RuntimePhase::Ready,
            cleanup_reconcile_attempted: false,
            active_home_cleanup_confirmed: false,
            active_home_fault: false,
            fixture_before_pi_report: None,
        }
    }
    /// Compatibility adapter for callers that have not yet queried Docker.
    /// Validates the grant and limits, freezes Docker with a new shutdown token,
    /// then delegates to [`Self::begin_with_docker`]. No cache observation is
    /// transferred by this adapter.
    pub fn begin(
        grant: HostGrant,
        endpoint: BrokerEndpoint,
        setup: RuntimeSetup,
    ) -> Result<Self, RuntimeBuildFailure> {
        // This owner may reconcile and forcibly remove previously recorded
        // managed containers during construction/cleanup. Read-only status
        // authority is therefore insufficient even before a new Pi starts.
        if !grant.permits(Action::Status) || !grant.permits(Action::Run) {
            return Err(RuntimeBuildFailure {
                error: RuntimeError::Grant,
                recovery: None,
                prelease_docker: None,
            });
        }
        endpoint
            .set_nonblocking()
            .map_err(|_| RuntimeBuildFailure {
                error: RuntimeError::Listener,
                recovery: None,
                prelease_docker: None,
            })?;

        // Validate constructors that neither spawn nor persist before recording
        // home-use debt. Failures here have no resources requiring recovery.
        let shutdown = Shutdown::new();
        let _validated_child = InteractiveChild::new(setup.interactive_limits, shutdown.clone())
            .map_err(|_| RuntimeBuildFailure {
                error: RuntimeError::Interactive,
                recovery: None,
                prelease_docker: None,
            })?;
        let socket = setup.socket.to_str().ok_or(RuntimeBuildFailure {
            error: RuntimeError::Docker,
            recovery: None,
            prelease_docker: None,
        })?;
        let docker = ManagedDocker::new(
            &setup.executable,
            &format!("unix://{socket}"),
            &setup.config,
            shutdown.clone(),
        )
        .map_err(|_| RuntimeBuildFailure {
            error: RuntimeError::Docker,
            recovery: None,
            prelease_docker: None,
        })?;
        Self::begin_with_docker(grant, endpoint, setup, docker)
    }

    #[cfg(test)]
    pub(crate) fn prepare_fixed_fixture_entry(
        mut prepared: crate::docker::PreparedManagedDocker,
        endpoint: BrokerEndpoint,
        fixture: crate::docker::GeneratedInfoFixture,
    ) -> Result<PreparedFixedRuntimeEntry, PreparedFixedRuntimeFailure> {
        match prepared.prepare_fixed_runtime_entry(&endpoint, &fixture) {
            Ok(setup) => Ok(PreparedFixedRuntimeEntry {
                prepared,
                setup,
                endpoint: Some(endpoint),
                _fixture: fixture,
            }),
            Err(error) => Err(PreparedFixedRuntimeFailure {
                prepared: Box::new(prepared),
                fixture: Box::new(fixture),
                error,
            }),
        }
    }

    /// Adopt the same frozen adapter used for cache and endpoint queries. Before
    /// acquiring the lease, all errors return it for explicit child polling.
    /// After acquisition, failures return the complete recovery owner instead.
    pub fn begin_with_docker(
        grant: HostGrant,
        endpoint: BrokerEndpoint,
        setup: RuntimeSetup,
        mut docker: ManagedDocker,
    ) -> Result<Self, RuntimeBuildFailure> {
        if !grant.permits(Action::Status) || !grant.permits(Action::Run) {
            return Err(Self::prelease_failure(RuntimeError::Grant, docker));
        }
        if docker.has_child() || docker.shutdown_token().is_requested() {
            return Err(Self::prelease_failure(RuntimeError::Docker, docker));
        }
        if endpoint.set_nonblocking().is_err() {
            return Err(Self::prelease_failure(RuntimeError::Listener, docker));
        }
        let shutdown = docker.shutdown_token();
        docker.configure_host_guard(&setup.image, setup.host_ports.clone());
        let child = match InteractiveChild::new(setup.interactive_limits, shutdown.clone()) {
            Ok(child) => child,
            Err(_) => return Err(Self::prelease_failure(RuntimeError::Interactive, docker)),
        };
        let active = docker.active_worktree_admission();
        if active
            && (!cfg!(test)
                || endpoint.host_access() != HostAccess::Offline
                || grant.permits(Action::Build)
                || setup.browser.is_some()
                || setup.postgres.is_some()
                || setup.stage_root.is_some()
                || setup.extensions.is_some()
                || setup.env.is_some())
        {
            return Err(Self::prelease_failure(RuntimeError::Lease, docker));
        }
        let (lease, home_debt_cleared) = if active {
            (None, 0)
        } else {
            // Only legacy debt can be cleared using a positive current-engine
            // home-volume absence observation.
            match HomeLease::broker_recovering(&setup.lease_root, &setup.volume, || {
                docker
                    .home_mounted(&setup.volume)
                    .map_err(|_| io::Error::other("home volume consumers unknown"))
            }) {
                Ok((lease, cleared)) => (Some(RuntimeLease::Legacy(lease)), cleared),
                Err(error) => {
                    let error = match error.kind() {
                        io::ErrorKind::WouldBlock => RuntimeError::HomeBusy,
                        io::ErrorKind::ResourceBusy => RuntimeError::HomeMounted,
                        _ => RuntimeError::Lease,
                    };
                    return Err(Self::prelease_failure(error, docker));
                }
            }
        };
        let inputs = RuntimeInputs {
            manifest_directory: setup.manifest_directory.clone(),
            run_directory: setup.run_directory.clone(),
            stage_root: setup.stage_root,
            extensions: setup.extensions,
            postgres: setup.postgres,
            env: setup.env,
            browser: setup.browser,
            run_id: setup.run_id.clone(),
            volume: setup.volume,
            image: setup.image,
            identity: setup.identity,
            workspace: setup.workspace,
            command: setup.command,
        };
        let address = endpoint.local_addr();
        let advertised_authority = endpoint.advertised_authority().to_owned();
        let host_access = endpoint.host_access();
        let mut owner = Self {
            address,
            advertised_authority: advertised_authority.clone(),
            host_access,
            grant,
            endpoint: Some(endpoint),
            connections: Vec::new(),
            network: None,
            apps: apps::AppRegistry::default(),
            shutdown: shutdown.clone(),
            docker: Some(docker),
            manifest: None,
            credential: None,
            // No credential creation has been attempted yet. This owner may
            // safely settle a pre-credential manifest/reconciliation failure
            // once the original run's durable resources are reconciled.
            credential_cleaned: true,
            browser_files: None,
            browser_files_cleaned: true,
            extension: None,
            extension_cleaned: true,
            extensions_list: None,
            extensions_list_cleaned: true,
            postgres_files: None,
            postgres_files_cleaned: true,
            pi_env: None,
            pi_env_cleaned: true,
            web_config: None,
            web_search: None,
            host_browser: None,
            home_debt_cleared,
            lease,
            child: Some(child),
            pending_pi_report: None,
            pending_terminal_exit_code: None,
            recorded_terminal_exit_code: None,
            pi_admitted: false,
            pi_guard_fault: false,
            setup: inputs,
            phase: RuntimePhase::RecoveryRequired,
            cleanup_reconcile_attempted: false,
            #[cfg(test)]
            active_home_cleanup_confirmed: false,
            #[cfg(test)]
            active_home_fault: false,
            #[cfg(test)]
            fixture_before_pi_report: None,
        };

        owner.manifest =
            match ResourceManifest::open_mode(&setup.manifest_directory, &setup.run_id, active) {
                Ok(manifest) => Some(manifest),
                Err(_) => return Err(owner.build_failure(RuntimeError::Manifest)),
            };
        #[cfg(test)]
        if active {
            use super::resources::managed_home::ManagedHome;
            let docker = owner.docker.as_mut().expect("construction owns Docker");
            let manifest = owner.manifest.as_ref().expect("construction owns manifest");
            let origin = match docker.mount_origin() {
                Ok(origin) => origin,
                Err(_) => return Err(owner.build_failure(RuntimeError::Docker)),
            };
            let home = match ManagedHome::prepare_for_runtime(
                manifest,
                docker.active_home_gate(),
                &owner.setup.volume,
                origin,
                docker.fixture_home_scope(),
            ) {
                Ok(home) => home,
                Err(_) => return Err(owner.build_failure(RuntimeError::Lease)),
            };
            let mut home = Box::new(home);
            let result = home.acquire(manifest, docker.active_home_gate());
            owner.lease = Some(RuntimeLease::Active(home));
            if result.is_err() {
                return Err(owner.build_failure(RuntimeError::Lease));
            }
        }
        if owner.reconcile().is_err() {
            return Err(owner.build_failure(RuntimeError::Reconcile));
        }
        // Creation may leave an uncertain partial private file on failure;
        // mark debt before calling it, not only after receiving an owner.
        owner.credential_cleaned = false;
        owner.credential = match RunCredential::create(
            &setup.run_directory,
            &format!("http://{advertised_authority}"),
        ) {
            Ok(credential) => Some(credential),
            Err(_) => return Err(owner.build_failure(RuntimeError::Credential)),
        };
        owner.phase = RuntimePhase::Preparing;
        Ok(owner)
    }

    fn prelease_failure(error: RuntimeError, docker: ManagedDocker) -> RuntimeBuildFailure {
        RuntimeBuildFailure {
            error,
            recovery: None,
            prelease_docker: Some(Box::new(docker)),
        }
    }

    fn build_failure(mut self, error: RuntimeError) -> RuntimeBuildFailure {
        self.phase = RuntimePhase::RecoveryRequired;
        RuntimeBuildFailure {
            error,
            recovery: Some(Box::new(self)),
            prelease_docker: None,
        }
    }

    pub(super) fn configure_web_search(&mut self, config: WebConfig) {
        self.web_config = Some(config);
    }

    #[cfg(test)]
    pub(crate) fn fixture_configure_web_search(&mut self) {
        self.configure_web_search(WebConfig::fixture_unconfigured());
    }

    #[cfg(test)]
    pub(crate) fn fixture_pending_pi_report(&self) -> bool {
        self.pending_pi_report.is_some()
    }
    #[cfg(test)]
    pub(crate) fn fixture_before_pi_report(&mut self, callback: impl FnOnce() + 'static) {
        self.fixture_before_pi_report = Some(Box::new(callback));
    }
    #[cfg(test)]
    pub(crate) fn fixture_guard_holder_reaped(&self) -> bool {
        self.docker
            .as_ref()
            .is_some_and(ManagedDocker::fixture_guard_holder_reaped)
    }

    /// Run the synchronous typed preflight, fixed account/home/credential probes,
    /// then durably start Pi. Status service begins when the caller resumes
    /// polling; these existing synchronous probe APIs can each occupy the calling
    /// thread for their documented bound.
    pub fn admit_and_start_pi(&mut self) -> Result<(), RuntimeError> {
        self.admit_and_start_pi_with(&mut |_| {})
    }

    /// [`Self::admit_and_start_pi`], reporting each step before it begins.
    pub fn admit_and_start_pi_with(
        &mut self,
        progress: &mut dyn FnMut(StartStep),
    ) -> Result<(), RuntimeError> {
        if !self.grant.permits(Action::Run) {
            return Err(RuntimeError::Grant);
        }
        if self.phase != RuntimePhase::Preparing || self.shutdown.is_requested() {
            return Err(RuntimeError::State);
        }
        let result = (|| {
            // The generated active lane currently supports only existing-volume
            // fixed probes. Host auxiliary helpers and the final Pi are not armed.
            #[cfg(test)]
            if matches!(&self.lease, Some(RuntimeLease::Active(_))) && self.web_config.is_some() {
                return Err(RuntimeError::Lease);
            }
            let docker = self.docker.as_mut().ok_or(RuntimeError::State)?;
            let manifest = self.manifest.as_mut().ok_or(RuntimeError::State)?;
            let credential = self.credential.as_ref().ok_or(RuntimeError::State)?;
            let child = self.child.as_mut().ok_or(RuntimeError::State)?;
            #[cfg(test)]
            let home = match &self.lease {
                Some(RuntimeLease::Active(home)) => Some(home.as_ref()),
                _ => None,
            };
            #[cfg(test)]
            let verify_home = |docker: &mut ManagedDocker,
                               manifest: &ResourceManifest|
             -> Result<(), RuntimeError> {
                if let Some(home) = home {
                    let origin = docker.mount_origin().map_err(|_| RuntimeError::Docker)?;
                    home.verify_held(
                        manifest,
                        docker.active_home_gate(),
                        &self.setup.volume,
                        &origin,
                    )
                    .map_err(|_| RuntimeError::Lease)?;
                }
                Ok(())
            };
            // A missing home is created and seeded first; existing homes are
            // never modified here and go through admission unchanged.
            progress(StartStep::Home);
            #[cfg(test)]
            verify_home(docker, manifest)?;
            docker
                .provision_home_associated(
                    manifest,
                    PROVISION_REQUEST,
                    &self.setup.volume,
                    &self.setup.image,
                    self.setup.identity,
                    #[cfg(test)]
                    home,
                )
                .map_err(failed(AdmissionStep::Provision))?;
            #[cfg(test)]
            verify_home(docker, manifest)?;
            docker
                .preflight(&self.setup.volume, &self.setup.image, self.setup.identity)
                .map_err(failed(AdmissionStep::Preflight))?;
            #[cfg(test)]
            verify_home(docker, manifest)?;
            docker
                .probe_account_associated(
                    manifest,
                    ACCOUNT_REQUEST,
                    &self.setup.image,
                    self.setup.identity,
                    #[cfg(test)]
                    home,
                )
                .map_err(failed(AdmissionStep::Account))?;
            #[cfg(test)]
            verify_home(docker, manifest)?;
            docker
                .probe_home_associated(
                    manifest,
                    HOME_REQUEST,
                    &self.setup.volume,
                    &self.setup.image,
                    self.setup.identity,
                    #[cfg(test)]
                    home,
                )
                .map_err(failed(AdmissionStep::Home))?;
            #[cfg(test)]
            verify_home(docker, manifest)?;
            docker
                .probe_credential_associated(
                    manifest,
                    CREDENTIAL_REQUEST,
                    credential,
                    &self.setup.image,
                    self.setup.identity,
                    #[cfg(test)]
                    home,
                )
                .map_err(failed(AdmissionStep::Credential))?;
            // Sidecar first: Pi's browser client needs it healthy. Its files
            // are debt from the first write until cleanup removes them.
            // Workspace runs (apps) and browser runs share one owned network.
            let network = if self.setup.browser.is_some() || self.grant.permits(Action::Build) {
                progress(StartStep::Network);
                Some(
                    docker
                        .create_run_network(manifest, NETWORK_REQUEST)
                        .map_err(failed(AdmissionStep::Network))?,
                )
            } else {
                None
            };
            // The database starts first: Pi's app may connect as soon as it runs.
            if let Some(postgres) = &self.setup.postgres {
                if !self.grant.permits(Action::Build) {
                    return Err(RuntimeError::Grant);
                }
                let network = network.as_ref().ok_or(RuntimeError::State)?;
                self.postgres_files_cleaned = false;
                let files = self.postgres_files.insert(
                    PostgresFiles::create(
                        &self.setup.run_directory,
                        &postgres.database,
                        postgres.image.data_root(),
                    )
                    .map_err(io_failed(AdmissionStep::PostgresFiles))?,
                );
                progress(StartStep::Postgres);
                docker
                    .start_postgres(
                        manifest,
                        POSTGRES_REQUEST,
                        crate::docker::PostgresInputs {
                            image: &postgres.image,
                            network,
                            database: &postgres.database,
                            env_file: files.env_path(),
                            max_connections: postgres.max_connections,
                        },
                    )
                    .map_err(failed(AdmissionStep::Postgres))?;
            }
            // Pi's private environment: Git trust for the workspace, which Docker
            // Desktop shows as root-owned at its host path, then the database,
            // then the project's own variables, which may name the database.
            let workdir = crate::docker::workspace::target(&self.setup.workspace)
                .map_err(|_| RuntimeError::State)?;
            let git_section: String = crate::docker::workspace::git_safe_directory(workdir)
                .iter()
                .map(|entry| format!("{entry}\n"))
                .collect();
            let postgres_section = self.postgres_files.as_ref().map(PostgresFiles::pi_section);
            let project_section = match &self.setup.env {
                Some(env) => Some(
                    super::pi_env::project_section(env, self.postgres_files.as_ref())
                        .ok_or_else(|| io::Error::other("env names a database this run lacks"))
                        .map_err(io_failed(AdmissionStep::PiEnv))?,
                ),
                None => None,
            };
            let web_section = self.web_config.take().map(|config| {
                let offline = web_search::host_offline()
                    || project_section.as_deref().is_some_and(|section| {
                        section.lines().any(|line| {
                            line.strip_prefix("PI_OFFLINE=")
                                .is_some_and(web_search::offline_value)
                        })
                    });
                self.web_search.insert(config.start(offline)).env_section()
            });
            let sections: Vec<&str> = std::iter::once(&git_section)
                .chain(&postgres_section)
                .chain(&project_section)
                .chain(&web_section)
                .map(String::as_str)
                .collect();
            self.pi_env_cleaned = false;
            self.pi_env = Some(
                PiEnvFile::create(&self.setup.run_directory, &sections)
                    .map_err(io_failed(AdmissionStep::PiEnv))?,
            );
            if let (Some(browser), Some(network)) = (&self.setup.browser, &network) {
                self.browser_files_cleaned = false;
                let files = self.browser_files.insert(
                    BrowserFiles::create(&self.setup.run_directory, browser.mode)
                        .map_err(io_failed(AdmissionStep::BrowserFiles))?,
                );
                progress(StartStep::Browser);
                match (browser.mode, &browser.image) {
                    (BrowserMode::Headless, Some(image)) => {
                        docker
                            .start_browser(
                                manifest,
                                BROWSER_REQUEST,
                                network,
                                BrowserInputs {
                                    image,
                                    identity: self.setup.identity,
                                    server: &files.server(),
                                    seccomp: &files.seccomp(),
                                },
                            )
                            .map_err(failed(AdmissionStep::Browser))?;
                        files
                            .write_command_metadata(browser.mode, None)
                            .map_err(io_failed(AdmissionStep::BrowserFiles))?;
                    }
                    (BrowserMode::Host, None) => {
                        let host = Self::start_host_browser(
                            docker,
                            manifest,
                            network,
                            files,
                            &self.setup.image,
                            self.setup.identity,
                        )?;
                        self.host_browser = Some(host);
                    }
                    _ => return Err(RuntimeError::State),
                }
            }
            // The workspace grant gives Pi the broker's app tools.
            let mut command = self.setup.command.clone();
            if self.browser_files.is_some() && command.is_empty() {
                command = docker
                    .resolve_pi_command(&self.setup.image, &command)
                    .map_err(failed(AdmissionStep::Pi))?;
            }
            if self.grant.permits(Action::Build) {
                self.extension_cleaned = false;
                self.extension = Some(
                    ExtensionFile::create(&self.setup.run_directory)
                        .map_err(io_failed(AdmissionStep::Extension))?,
                );
                command.extend([
                    "--extension".to_owned(),
                    crate::docker::PI_EXTENSION.to_owned(),
                ]);
            }
            if self.browser_files.is_some() {
                command.extend([
                    "--extension".to_owned(),
                    crate::browser::command::BROKER_EXTENSION.to_owned(),
                ]);
            }
            if let Some(manifest) = &self.setup.extensions {
                self.extensions_list_cleaned = false;
                self.extensions_list = Some(
                    ExtensionsList::create(&self.setup.run_directory, manifest)
                        .map_err(io_failed(AdmissionStep::ExtensionsList))?,
                );
            }
            let paths = self
                .browser_files
                .as_ref()
                .map(|files| (files.client(), files.skills()));
            // Pithos's own host services, past the host guard.
            let host_ports: Vec<u16> = std::iter::once(self.address.port())
                .chain(self.web_search.as_ref().and_then(WebSession::host_port))
                .chain(self.host_browser.as_ref().map(|host| host.bridge_port()))
                .collect();
            progress(StartStep::Pi);
            #[cfg(test)]
            if let Some(home) = home {
                verify_home(docker, manifest)?;
                if !home.permits_pi() {
                    return Err(RuntimeError::Lease);
                }
            }
            docker
                .start_pi_with_search_socket(
                    manifest,
                    child,
                    PI_REQUEST,
                    PiInputs {
                        volume: &self.setup.volume,
                        image: &self.setup.image,
                        identity: self.setup.identity,
                        workspace: &self.setup.workspace,
                        credential,
                        command: &command,
                        host_access: self.host_access,
                        host_ports: &host_ports,
                        network: network.as_ref(),
                        browser: paths
                            .as_ref()
                            .map(|(client, skills)| PiBrowser { client, skills }),
                        extension: self.extension.as_ref().map(ExtensionFile::path),
                        extensions_list: self.extensions_list.as_ref().map(ExtensionsList::path),
                        env_file: self.pi_env.as_ref().map(PiEnvFile::path),
                    },
                    self.web_search.as_ref().and_then(WebSession::socket_source),
                    #[cfg(test)]
                    home,
                )
                .map_err(failed(AdmissionStep::Pi))?;
            // Kept for app requests while Pi runs.
            Ok(network)
        })();
        match result {
            Ok(network) => {
                self.network = network;
                self.pi_admitted = true;
                self.phase = RuntimePhase::Ready;
                Ok(())
            }
            Err(error) => {
                drop(self.web_search.take());
                drop(self.host_browser.take());
                self.phase = RuntimePhase::RecoveryRequired;
                Err(error)
            }
        }
    }

    /// Host mode: the run gateway, then the host Chrome proxied through it,
    /// then Pi's connection file and `/browser` metadata.
    fn start_host_browser(
        docker: &mut ManagedDocker,
        manifest: &mut ResourceManifest,
        network: &RunNetwork,
        files: &BrowserFiles,
        image: &ImmutableImageId,
        identity: HostIdentity,
    ) -> Result<crate::browser::host::HostBrowser, RuntimeError> {
        if !cfg!(target_os = "macos") {
            return Err(failed(AdmissionStep::Browser)(
                "--browser=host requires macOS with Docker Desktop",
            ));
        }
        let port = docker
            .start_gateway(
                manifest,
                BROWSER_REQUEST,
                network,
                crate::docker::GatewayInputs {
                    image,
                    identity,
                    script: &files.gateway(),
                },
            )
            .map_err(failed(AdmissionStep::Browser))?;
        #[cfg(target_os = "macos")]
        crate::browser::wait_for_gateway(port).map_err(failed(AdmissionStep::Browser))?;
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                failed(AdmissionStep::Browser)("HOME is required for the host browser")
            })?;
        let host = crate::browser::host::HostBrowser::start(
            &home,
            &home.join(crate::browser::HOST_STATE_DIR),
            port,
            files.chrome_log(),
        )
        .map_err(failed(AdmissionStep::Browser))?;
        files
            .write_host_client(&host.client_config())
            .map_err(io_failed(AdmissionStep::BrowserFiles))?;
        files
            .write_command_metadata(BrowserMode::Host, Some(host.profile()))
            .map_err(io_failed(AdmissionStep::BrowserFiles))?;
        Ok(host)
    }

    /// One fair loop turn: accept at most one connection, poll every active
    /// connection once, poll Pi once, and observe shared shutdown. During stop,
    /// sockets are dropped before local-child and daemon settlement.
    pub fn poll(&mut self) -> Result<RuntimePoll, RuntimeError> {
        if matches!(self.phase, RuntimePhase::Complete) {
            return Ok(RuntimePoll::Complete);
        }
        if self.shutdown.is_requested()
            || matches!(
                self.phase,
                RuntimePhase::Stopping | RuntimePhase::RecoveryRequired
            )
        {
            return Ok(self.poll_cleanup_inner(false));
        }

        #[cfg(test)]
        if self.phase == RuntimePhase::Ready
            && matches!(&self.lease, Some(RuntimeLease::Active(_)))
            && !self.active_home_binding_valid()
        {
            self.active_home_fault = true;
            self.shutdown.request(ShutdownReason::Requested);
            self.phase = RuntimePhase::Stopping;
            return Ok(self.poll_cleanup_inner(false));
        }
        if self
            .docker
            .as_ref()
            .is_some_and(|d| d.active_worktree_admission())
        {
            if self.poll_pi()? {
                self.shutdown.request(ShutdownReason::Requested);
                self.phase = RuntimePhase::Stopping;
                return Ok(self.poll_cleanup_inner(false));
            }
            if self.shutdown.is_requested() {
                return Ok(self.poll_cleanup_inner(false));
            }
            if let Some(docker) = self.docker.as_mut() {
                if docker.poll_child() == PreflightChildState::Unresolved {
                    self.phase = RuntimePhase::RecoveryRequired;
                    return Ok(RuntimePoll::RecoveryRequired);
                }
            }
        }
        self.accept_one()?;
        self.poll_connections();
        if self.poll_pi()? {
            self.shutdown.request(ShutdownReason::Requested);
            self.phase = RuntimePhase::Stopping;
        }
        if self.shutdown.is_requested() {
            Ok(self.poll_cleanup_inner(false))
        } else {
            Ok(RuntimePoll::Running)
        }
    }

    /// Explicitly request shutdown and execute one cleanup step.
    pub fn request_shutdown(&mut self, reason: ShutdownReason) -> RuntimePoll {
        if self.phase == RuntimePhase::Complete {
            return RuntimePoll::Complete;
        }
        self.shutdown.request(reason);
        if self.phase != RuntimePhase::RecoveryRequired {
            self.phase = RuntimePhase::Stopping;
        }
        self.poll_cleanup_inner(false)
    }

    /// Retry one cleanup reconciliation after a previous recovery result. This
    /// never retries admission or Pi launch and still requires local settlement.
    pub fn poll_cleanup(&mut self) -> RuntimePoll {
        if self.phase == RuntimePhase::Complete {
            return RuntimePoll::Complete;
        }
        self.shutdown.request(ShutdownReason::Requested);
        self.poll_cleanup_inner(true)
    }

    fn accept_one(&mut self) -> Result<(), RuntimeError> {
        if self.connections.len() >= MAX_STATUS_CONNECTIONS || !self.grant.permits(Action::Status) {
            return Ok(());
        }
        let Some(endpoint) = self.endpoint.as_ref() else {
            return Ok(());
        };
        let stream = match endpoint.listener().accept() {
            Ok((stream, _)) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(());
            }
            Err(_) => {
                self.phase = RuntimePhase::RecoveryRequired;
                return Err(RuntimeError::Status);
            }
        };
        let credential = self.credential.as_ref().ok_or(RuntimeError::State)?;
        let connection = ApiConnection::new(
            stream,
            credential.token(),
            &self.advertised_authority,
            self.shutdown.clone(),
        )
        .map_err(|_| {
            self.phase = RuntimePhase::RecoveryRequired;
            RuntimeError::Status
        })?;
        self.connections.push(connection);
        Ok(())
    }

    /// Poll each connection once. A surfaced request is handled to completion
    /// here (Docker work included) and answered before the next connection.
    fn poll_connections(&mut self) {
        let mut connections = std::mem::take(&mut self.connections);
        connections.retain_mut(|connection| match connection.poll() {
            ApiPoll::Pending => true,
            ApiPoll::Request(ApiRequest::Status) => {
                connection.respond_status(self.snapshot());
                true
            }
            ApiPoll::Request(request) => {
                let (status, body) = self.app_request(request);
                connection.respond(status, &body);
                true
            }
            ApiPoll::Finished | ApiPoll::Failed(_) => false,
        });
        self.connections = connections;
    }

    /// Returns true when a finished Pi was durably recorded.
    fn poll_pi(&mut self) -> Result<bool, RuntimeError> {
        // A Finished report is one-shot local-reap evidence. Always retry that
        // evidence before touching the child owner again.
        if self.pending_pi_report.is_some() {
            return self.record_pending_pi_report();
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(false);
        };
        if child.is_in_flight()
            && self
                .docker
                .as_mut()
                .is_some_and(|docker| !docker.poll_pi_guard_health())
        {
            self.pi_guard_fault = true;
            self.shutdown.request(ShutdownReason::Requested);
            child.request_shutdown(ShutdownReason::Requested);
        }
        match child.poll() {
            InteractivePoll::Running => {
                if !child.healthy_attachment()
                    && self
                        .docker
                        .as_ref()
                        .is_some_and(|d| d.active_worktree_admission())
                {
                    // Poll can retain a faulted child until the reap deadline.
                    // That ownership is not liveness for admitting an App.
                    self.docker.as_mut().unwrap().invalidate_pi_attach();
                    self.shutdown.request(ShutdownReason::Requested);
                    child.request_shutdown(ShutdownReason::Requested);
                    self.phase = RuntimePhase::Stopping;
                }
                Ok(false)
            }
            InteractivePoll::Idle => Ok(false),
            InteractivePoll::Finished(report) => {
                self.retain_pi_report(report);
                self.record_pending_pi_report()
            }
            InteractivePoll::RestoreFailed(_) | InteractivePoll::UnresolvedReaping(_) => {
                if let Some(docker) = self.docker.as_mut() {
                    docker.invalidate_pi_attach();
                }
                self.phase = RuntimePhase::RecoveryRequired;
                Err(RuntimeError::Cleanup)
            }
        }
    }

    fn retain_pi_report(&mut self, report: InteractiveReport) {
        let code = Self::exit_code(&report);
        let lifecycle_fault = self.pi_guard_fault;
        #[cfg(test)]
        let lifecycle_fault = lifecycle_fault || self.active_home_fault;
        self.pending_terminal_exit_code = Some(if lifecycle_fault && code == 0 {
            1
        } else {
            code
        });
        self.pending_pi_report = Some(report);
    }

    fn record_pending_pi_report(&mut self) -> Result<bool, RuntimeError> {
        #[cfg(test)]
        if let Some(callback) = self.fixture_before_pi_report.take() {
            callback();
        }
        #[cfg(test)]
        if matches!(&self.lease, Some(RuntimeLease::Active(_))) && !self.active_home_binding_valid()
        {
            self.mark_active_home_fault();
            self.phase = RuntimePhase::RecoveryRequired;
            self.shutdown.request(ShutdownReason::Requested);
            return Ok(false);
        }
        let report = self.pending_pi_report.as_ref().ok_or(RuntimeError::State)?;
        let result = self
            .docker
            .as_mut()
            .ok_or(RuntimeError::State)?
            .record_pi_exit(
                self.manifest.as_mut().ok_or(RuntimeError::State)?,
                PI_REQUEST,
                report,
            );
        if result.is_err() {
            self.phase = RuntimePhase::RecoveryRequired;
            return Err(RuntimeError::Reconcile);
        }
        self.pending_pi_report = None;
        if self.pi_admitted {
            self.recorded_terminal_exit_code = self.pending_terminal_exit_code.take();
        }
        Ok(true)
    }

    fn exit_code(report: &InteractiveReport) -> u8 {
        if report.wait_error.is_some() || report.signal_error.is_some() {
            return 1;
        }
        let status = match &report.outcome {
            Outcome::Exited(status) => status,
            Outcome::Stopped { reason, status } => {
                match reason {
                    StopReason::Shutdown(ShutdownReason::Interrupt) => return 130,
                    StopReason::Shutdown(ShutdownReason::Terminate) => return 143,
                    _ => {}
                }
                status
            }
            Outcome::UnresolvedReaping { .. } => return 1,
        };
        status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .or_else(|| {
                status
                    .signal()
                    .and_then(|signal| signal.checked_add(128))
                    .and_then(|code| u8::try_from(code).ok())
            })
            .unwrap_or(1)
    }

    fn reopen_manifest(&mut self) -> Result<(), RuntimeError> {
        // Dropping the poisoned handle releases its journal lease. Reopening
        // only restores the same run's durable state; it never replays work or
        // adopts evidence from another directory/resource.
        drop(self.manifest.take());
        match ResourceManifest::open(&self.setup.manifest_directory, &self.setup.run_id) {
            Ok(manifest) => {
                self.manifest = Some(manifest);
                Ok(())
            }
            Err(_) => {
                self.phase = RuntimePhase::RecoveryRequired;
                Err(RuntimeError::Manifest)
            }
        }
    }

    #[cfg(test)]
    fn active_home_binding_valid(&self) -> bool {
        match (&self.lease, &self.manifest, &self.docker) {
            (Some(RuntimeLease::Active(home)), Some(manifest), Some(docker)) => home
                .verify_binding(manifest, docker.active_home_gate())
                .is_ok(),
            _ => false,
        }
    }

    #[cfg(test)]
    fn mark_active_home_fault(&mut self) {
        if self.pi_admitted || self.pending_pi_report.is_some() {
            self.active_home_fault = true;
            if self.pending_terminal_exit_code == Some(0) {
                self.pending_terminal_exit_code = Some(1);
            }
            if self.recorded_terminal_exit_code == Some(0) {
                self.recorded_terminal_exit_code = Some(1);
            }
        }
    }

    #[cfg(test)]
    fn poll_active_home_local_only(&mut self) -> RuntimePoll {
        // Invalid home evidence cannot authorize publication or reconciliation,
        // but must not strand an already-owned interactive or finite child.
        self.phase = RuntimePhase::RecoveryRequired;
        self.mark_active_home_fault();
        let mut running = false;
        if let Some(child) = self.child.as_mut().filter(|child| child.is_in_flight()) {
            self.active_home_fault = true;
            self.shutdown.request(ShutdownReason::Requested);
            child.request_shutdown(ShutdownReason::Requested);
            if let Some(docker) = self.docker.as_mut() {
                docker.invalidate_pi_attach();
            }
            match child.poll() {
                InteractivePoll::Running => running = true,
                InteractivePoll::Finished(report) => self.retain_pi_report(report),
                _ => {}
            }
        }
        if let Some(docker) = self.docker.as_mut() {
            running |= docker.poll_child() == PreflightChildState::Running;
            running |= docker.poll_retained_guard_clients();
        }
        if running {
            RuntimePoll::Running
        } else {
            RuntimePoll::RecoveryRequired
        }
    }

    fn poll_cleanup_inner(&mut self, explicit_retry: bool) -> RuntimePoll {
        drop(self.endpoint.take());
        drop(self.web_search.take());
        // Close the host Chrome before its gateway and files go.
        drop(self.host_browser.take());
        self.connections.clear();
        if self.phase != RuntimePhase::RecoveryRequired {
            self.phase = RuntimePhase::Stopping;
        }
        // Retain the exact active home association through consumer cleanup.
        // Do not reopen a missing, poisoned or replaced manifest yet.
        #[cfg(test)]
        if self
            .docker
            .as_ref()
            .is_some_and(ManagedDocker::active_worktree_admission)
            && !matches!(&self.lease, Some(RuntimeLease::Legacy(_)))
            && !self.active_home_binding_valid()
        {
            return self.poll_active_home_local_only();
        }

        // Construction may have failed while opening the manifest, before any
        // credential or Docker mutation. Explicit recovery can retry that same
        // run's private directory once the host has restored it. The same
        // reopen also repairs a poisoned exit-report or settlement write;
        // neither path fabricates an observation or adopts a different run.
        let can_reopen = true;
        #[cfg(test)]
        let can_reopen = can_reopen && !matches!(&self.lease, Some(RuntimeLease::Active(_)));
        if explicit_retry
            && can_reopen
            && (self.manifest.is_none()
                || self.pending_pi_report.is_some()
                || self
                    .manifest
                    .as_ref()
                    .is_some_and(ResourceManifest::is_poisoned))
            && self.reopen_manifest().is_err()
        {
            return RuntimePoll::RecoveryRequired;
        }
        match self.poll_pi() {
            Ok(true) => {}
            Ok(false) => {
                if self
                    .child
                    .as_ref()
                    .is_some_and(InteractiveChild::is_in_flight)
                {
                    return RuntimePoll::Running;
                }
            }
            Err(_) => return RuntimePoll::RecoveryRequired,
        }

        #[cfg(test)]
        if matches!(&self.lease, Some(RuntimeLease::Active(_))) && !self.active_home_binding_valid()
        {
            return self.poll_active_home_local_only();
        }
        let Some(docker) = self.docker.as_mut() else {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        };
        match docker.poll_child() {
            PreflightChildState::Running => return RuntimePoll::Running,
            PreflightChildState::Unresolved => {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            PreflightChildState::Idle | PreflightChildState::Settled => {}
        }
        if docker.has_child() {
            return RuntimePoll::Running;
        }

        if explicit_retry {
            self.cleanup_reconcile_attempted = false;
            #[cfg(test)]
            {
                self.active_home_cleanup_confirmed = false;
            }
        }
        if !self.cleanup_reconcile_attempted {
            self.cleanup_reconcile_attempted = true;
            if self.reconcile().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                #[cfg(test)]
                if matches!(&self.lease, Some(RuntimeLease::Active(_)))
                    && !self.active_home_binding_valid()
                {
                    return self.poll_active_home_local_only();
                }
                return RuntimePoll::RecoveryRequired;
            }
            #[cfg(test)]
            {
                self.active_home_cleanup_confirmed = true;
            }
        }
        #[cfg(test)]
        if matches!(&self.lease, Some(RuntimeLease::Active(_)))
            && !self.active_home_cleanup_confirmed
        {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        let settled = self
            .manifest
            .as_ref()
            .is_some_and(ResourceManifest::is_settled);
        if !settled
            || self
                .child
                .as_ref()
                .is_some_and(InteractiveChild::is_in_flight)
            || self.docker.as_ref().is_some_and(ManagedDocker::has_child)
        {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }

        #[cfg(test)]
        if matches!(&self.lease, Some(RuntimeLease::Active(_))) && !self.active_home_binding_valid()
        {
            return self.poll_active_home_local_only();
        }
        if let Some(credential) = self.credential.as_mut() {
            if credential.cleanup().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            self.credential = None;
            self.credential_cleaned = true;
        } else if !self.credential_cleaned {
            // Credential creation may have left a partial private file. Without
            // its owner handle the runtime has no authority to inspect/remove it.
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        // Only after reconciliation: containers bound these files.
        if let Some(files) = self.browser_files.as_mut() {
            if files.cleanup().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            self.browser_files = None;
            self.browser_files_cleaned = true;
        } else if !self.browser_files_cleaned {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        if let Some(file) = self.extension.as_mut() {
            if file.cleanup().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            self.extension = None;
            self.extension_cleaned = true;
        } else if !self.extension_cleaned {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        if let Some(files) = self.postgres_files.as_mut() {
            if files.cleanup().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            self.postgres_files = None;
            self.postgres_files_cleaned = true;
        } else if !self.postgres_files_cleaned {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        if let Some(file) = self.pi_env.as_mut() {
            if file.cleanup().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            self.pi_env = None;
            self.pi_env_cleaned = true;
        } else if !self.pi_env_cleaned {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        if let Some(file) = self.extensions_list.as_mut() {
            if file.cleanup().is_err() {
                self.phase = RuntimePhase::RecoveryRequired;
                return RuntimePoll::RecoveryRequired;
            }
            self.extensions_list = None;
            self.extensions_list_cleaned = true;
        } else if !self.extensions_list_cleaned {
            self.phase = RuntimePhase::RecoveryRequired;
            return RuntimePoll::RecoveryRequired;
        }
        if self.finish_home().is_err() {
            self.phase = RuntimePhase::RecoveryRequired;
            #[cfg(test)]
            if matches!(&self.lease, Some(RuntimeLease::Active(_)))
                && !self.active_home_binding_valid()
            {
                self.mark_active_home_fault();
            }
            return RuntimePoll::RecoveryRequired;
        }
        // Decide signal precedence only after durable Pi evidence, daemon
        // reconciliation, credential removal and home release. An OS signal may
        // win the shared shutdown token after Pi was reaped (including during a
        // failed manifest write/retry), but a signal arriving after completion
        // must not retroactively change the published result.
        if self.recorded_terminal_exit_code.is_some() {
            match self.shutdown.reason() {
                Some(ShutdownReason::Interrupt) => self.recorded_terminal_exit_code = Some(130),
                Some(ShutdownReason::Terminate) => self.recorded_terminal_exit_code = Some(143),
                _ => {}
            }
        }
        self.phase = RuntimePhase::Complete;
        RuntimePoll::Complete
    }

    fn finish_home(&mut self) -> Result<(), RuntimeError> {
        #[cfg(test)]
        if let Some(RuntimeLease::Active(home)) = &mut self.lease {
            let docker = self.docker.as_mut().ok_or(RuntimeError::Cleanup)?;
            let manifest = self.manifest.as_ref().ok_or(RuntimeError::Cleanup)?;
            let origin = docker
                .active_home_cleanup_origin()
                .map_err(|_| RuntimeError::Cleanup)?;
            return home
                .finish_consumers(manifest, docker.active_home_gate(), &origin)
                .map_err(|_| RuntimeError::Cleanup);
        }
        let Some(RuntimeLease::Legacy(lease)) = self.lease.take() else {
            return Err(RuntimeError::Cleanup);
        };
        lease.finish().map_err(|_| RuntimeError::Cleanup)
    }

    fn reconcile(&mut self) -> Result<(), RuntimeError> {
        self.docker
            .as_mut()
            .ok_or(RuntimeError::State)?
            .reconcile_probes_associated(
                self.manifest.as_mut().ok_or(RuntimeError::State)?,
                #[cfg(test)]
                match &self.lease {
                    Some(RuntimeLease::Active(home)) => Some(home.as_ref()),
                    _ => None,
                },
            )
            .map_err(|_| RuntimeError::Reconcile)
    }

    /// Poll with a caller-selected sleep until Complete or RecoveryRequired.
    /// This helper does not own signals or process exit and cannot bound kernel
    /// stalls inside the existing synchronous Docker methods.
    pub fn run_until_terminal(&mut self, poll_interval: Duration) -> RuntimePoll {
        loop {
            match self.poll() {
                Ok(RuntimePoll::Running) => std::thread::sleep(poll_interval),
                Ok(terminal) => return terminal,
                Err(_) => return RuntimePoll::RecoveryRequired,
            }
        }
    }

    /// How many dead runs' home markers this run cleared at start.
    pub fn home_debt_cleared(&self) -> usize {
        self.home_debt_cleared
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    pub fn advertised_authority(&self) -> &str {
        &self.advertised_authority
    }

    pub fn host_access(&self) -> HostAccess {
        self.host_access
    }

    pub fn shutdown_token(&self) -> Shutdown {
        self.shutdown.clone()
    }

    pub fn phase(&self) -> RuntimePhase {
        self.phase
    }

    /// Sanitized local Pi disposition, available only after the admitted Pi's
    /// report is durable, Docker is reconciled, and the credential and lease
    /// have been released. A signal maps to `128 + signal`; unknown disposition
    /// maps to failure (1). OS-signal shutdown takes precedence over Pi status.
    pub fn terminal_exit_code(&self) -> Option<u8> {
        (self.phase == RuntimePhase::Complete)
            .then_some(self.recorded_terminal_exit_code)
            .flatten()
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            phase: match self.phase {
                RuntimePhase::Preparing => Phase::Preparing,
                RuntimePhase::Ready => Phase::Ready,
                RuntimePhase::Stopping => Phase::Stopping,
                RuntimePhase::RecoveryRequired => Phase::RecoveryRequired,
                RuntimePhase::Complete => Phase::Stopping,
            },
        }
    }

    pub fn active_status_connections(&self) -> usize {
        self.connections.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{HomeRejection, OwnedProbeError as ProbeError};

    #[test]
    fn admission_failure_names_the_step_and_cause() {
        let error =
            failed(AdmissionStep::Home)(ProbeError::HomeRejected(HomeRejection::SpecialFile));
        let message = error.to_string();
        assert!(
            message.starts_with(
                "home check failed: the Pi home was rejected: it holds a FIFO or device file"
            ),
            "{message}"
        );
        assert!(message.ends_with("; retain evidence"), "{message}");
    }

    #[test]
    fn admission_io_failure_keeps_only_the_kind() {
        let error = io_failed(AdmissionStep::Extension)(io::Error::other("/private/host/path"));
        assert_eq!(
            error.to_string(),
            "app tools setup failed: other error; retain evidence"
        );
    }
}
