//! Explicit host-only coordinator for a single managed Pi run, driven by
//! `pithos --broker=...`.
//! Callers retain construction failures and poll their prelease Docker child or
//! recovery runtime; dropping an unsettled owner does not reap or reconcile.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use super::{
    grant::{Action, HostGrant},
    runtime::{
        BrokerRuntime, RuntimeBrowser, RuntimeBuildFailure, RuntimeError, RuntimePoll,
        RuntimePostgres, RuntimeSetup, StartStep,
    },
    state::HostRunState,
    transport::{BrokerEndpoint, HostAccess},
};
use crate::{
    browser::BrowserSelection,
    config::{self, SessionStorage},
    docker::{
        HostDockerSnapshot, HostIdentity, ManagedDocker, PreflightChildState, PreflightError,
        VolumeName,
    },
    dockerfile::PI_LAUNCH_ARGV,
    lifecycle::{InteractiveLimits, Shutdown, ShutdownReason, SignalGuard},
};
use saphyr::YamlOwned;
use std::{
    env,
    ffi::OsString,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

/// All selections supplied by the host, never inferred from the project,
/// PATH or Docker context. The lease root must match the trusted process HOME
/// used by legacy home consumers. Directories must already exist.
pub struct HostInputs {
    pub workspace: PathBuf,
    pub pithos: Vec<u8>,
    pub executable: PathBuf,
    pub socket: PathBuf,
    pub config: PathBuf,
    pub stage_root: PathBuf,
    pub run_directory: PathBuf,
    pub manifest_directory: PathBuf,
    pub lease_root: PathBuf,
    pub run_id: String,
    /// Must be empty; the coordinator supplies the fixed managed Pi argv.
    pub command: Vec<String>,
    pub interactive_limits: InteractiveLimits,
}

/// Static, redacted diagnostics. Failure ownership is returned separately.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("host workspace is not a canonical trusted project directory")]
    Workspace,
    #[error("host project configuration is unsupported for managed Pi")]
    Config,
    #[error("host identity is unsupported")]
    Identity,
    #[error("host command must be empty; only managed Pi can be launched")]
    Command,
    #[error("host run ID is invalid")]
    RunId,
    #[error("host grant does not permit managed Pi run")]
    Grant,
    #[error("host private directory selection is unsafe")]
    Directory,
    #[error("host volume selection is invalid")]
    Volume,
    #[error("host signal ownership unavailable")]
    Signals,
    #[error("host Docker selection unavailable")]
    Docker,
    #[error(transparent)]
    WorktreeAdmission(PreflightError),
    #[error("host {0} image unavailable: {1}")]
    Image(ImageKind, PreflightError),
    #[error("host broker endpoint unavailable")]
    Endpoint,
    #[error(transparent)]
    WebSearch(#[from] crate::web_search::WebConfigError),
    #[error("host runtime failed: {0}")]
    Runtime(#[from] RuntimeError),
}

/// Which managed image a start could not resolve or build.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ImageKind {
    #[error("Pi")]
    Pi,
    #[error("browser")]
    Browser,
    #[error("Postgres")]
    Postgres,
}

/// Fully checked static selections. This does not freeze filesystem metadata:
/// downstream owners revalidate when they use each selection.
pub struct ValidatedHostInputs {
    input: HostInputs,
    yaml: YamlOwned,
    identity: HostIdentity,
    project: String,
    volume: VolumeName,
    sessions: SessionStorage,
    browser: BrowserSelection,
    postgres: Option<config::PostgresConfig>,
    env: Option<config::EnvConfig>,
    progress: Option<Box<dyn FnMut(StartStep)>>,
    transition: Option<crate::worktree_trust::transition::TransitionGate>,
}

/// The bundled skill, mounted read-only for browser-enabled runs.
const BROWSER_SKILL: &str = "/run/pithos-browser/skills/browser-automation";

fn trusted_directory(path: &Path, private: bool) -> bool {
    if !path.is_absolute()
        || !fs::canonicalize(path).is_ok_and(|canonical| canonical.as_os_str() == path.as_os_str())
    {
        return false;
    }
    // SAFETY: scalar process query, no pointers or failure sentinel.
    let uid = unsafe { libc::geteuid() };
    path.ancestors().all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|m| {
            let sticky_root = ancestor != path && m.uid() == 0 && m.mode() & 0o1000 != 0;
            m.is_dir()
                && [0, uid].contains(&m.uid())
                && (m.mode() & 0o022 == 0 || sticky_root)
                && (ancestor != path || m.uid() == uid && (!private || m.mode() & 0o777 == 0o700))
        })
    })
}

fn lease_root_matches_home(lease_root: &Path, home: &Path) -> bool {
    trusted_directory(home, false)
        && lease_root.as_os_str() == home.join(".pithos-home-leases").as_os_str()
}

fn lease_root_matches_current_home(lease_root: &Path) -> bool {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .is_some_and(|home| lease_root_matches_home(lease_root, Path::new(&home)))
}

fn validate_project(
    workspace: &Path,
    pithos: &[u8],
) -> Result<(YamlOwned, HostIdentity, String), HostError> {
    if !trusted_directory(workspace, false) || crate::docker::workspace::target(workspace).is_err()
    {
        return Err(HostError::Workspace);
    }
    let project = crate::project::name_from_path(workspace).ok_or(HostError::Workspace)?;
    let yaml = config::load(pithos).map_err(|_| HostError::Config)?;
    config::session_storage(&yaml).map_err(|_| HostError::Config)?;
    let identity = HostIdentity::effective().map_err(|_| HostError::Identity)?;
    VolumeName::new(&format!("pithos-home-{project}")).map_err(|_| HostError::Volume)?;
    Ok((yaml, identity, project))
}

#[cfg(test)]
struct PreparedProjectSelection {
    workspace: PathBuf,
    workspace_pin: fs::File,
    workspace_identity: crate::worktree_trust::Identity,
    identity: HostIdentity,
    project: String,
    volume: VolumeName,
    fixed_scope: bool,
}

#[cfg(test)]
impl PreparedProjectSelection {
    fn open_workspace(path: &Path) -> Result<fs::File, HostError> {
        use std::os::unix::fs::OpenOptionsExt;
        if !trusted_directory(path, false) {
            return Err(HostError::Workspace);
        }
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| HostError::Workspace)
    }
    fn capture(grant: HostGrant, workspace: &Path, pithos: &[u8]) -> Result<Self, HostError> {
        let (yaml, identity, project) = validate_project(workspace, pithos)?;
        let workspace_pin = Self::open_workspace(workspace)?;
        let workspace_identity = crate::worktree_trust::Identity::capture(&workspace_pin)
            .map_err(|_| HostError::Workspace)?;
        let volume =
            VolumeName::new(&format!("pithos-home-{project}")).map_err(|_| HostError::Volume)?;
        // This is only the project's eligibility for the narrow fixture;
        // neither these settings nor the managed grant admit a client.
        let fixed_scope = grant == HostGrant::managed_pi_run()
            && config::session_storage(&yaml)
                .is_ok_and(|storage| storage == SessionStorage::Volume)
            && yaml.as_mapping().is_some_and(|mapping| {
                mapping.iter().all(|(key, value)| match key.as_str() {
                    Some("sessions") => true,
                    Some("toolchains") => value.as_mapping().is_some_and(|tools| tools.is_empty()),
                    _ => false,
                })
            });
        let selection = Self {
            workspace: workspace.to_owned(),
            workspace_pin,
            workspace_identity,
            identity,
            project,
            volume,
            fixed_scope,
        };
        selection
            .verify()
            .then_some(selection)
            .ok_or(HostError::Workspace)
    }
    fn verify(&self) -> bool {
        HostIdentity::effective().is_ok_and(|id| id == self.identity)
            && crate::project::name_from_path(&self.workspace).as_ref() == Some(&self.project)
            && crate::worktree_trust::Identity::capture(&self.workspace_pin)
                .is_ok_and(|id| id == self.workspace_identity)
            && Self::open_workspace(&self.workspace)
                .and_then(|file| {
                    crate::worktree_trust::Identity::capture(&file)
                        .map_err(|_| HostError::Workspace)
                })
                .is_ok_and(|id| id == self.workspace_identity)
    }
    fn binding(&self) -> (&Path, &str, &VolumeName, HostIdentity) {
        (&self.workspace, &self.project, &self.volume, self.identity)
    }
}

#[cfg(test)]
struct ActiveStatePreparation {
    gate: crate::worktree_trust::transition::TransitionGate,
    project: PreparedProjectSelection,
    controls: crate::worktree_trust::admission::BrokerControlOwner,
    process_home: OsString,
    snapshot: HostDockerSnapshot,
    names: crate::docker::CandidateSelection,
    planned_controls: Vec<PathBuf>,
    plan_invalidated: bool,
    state: Option<HostRunState>,
    selection: Option<crate::docker::FrozenHostSelection>,
}

#[cfg(test)]
fn active_state_control_names(
    home: &Path,
    names: &crate::docker::CandidateSelection,
) -> Result<Vec<PathBuf>, HostError> {
    let unavailable = || HostError::WorktreeAdmission(PreflightError::WorktreeAdmission);
    let mut controls = super::state::HostStateLayout::for_home(home).controls();
    controls
        .extend(crate::web_search::dynamic_control_paths_under(home).map_err(|_| unavailable())?);
    controls.push(env::current_exe().map_err(|_| unavailable())?);
    let resolved = controls
        .iter()
        .map(|path| crate::docker::planned_control_route(path))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| unavailable())?;
    controls.extend(resolved);
    controls.extend(names.control_names().map_err(|_| HostError::Docker)?);
    controls.sort();
    controls.dedup();
    Ok(controls)
}

#[cfg(test)]
pub(crate) struct BrokerPreparationCustody {
    controls: crate::worktree_trust::admission::BrokerControlOwner,
    project: PreparedProjectSelection,
    process_home: OsString,
    snapshot: HostDockerSnapshot,
    names: crate::docker::CandidateSelection,
    planned_controls: Vec<PathBuf>,
    state: HostRunState,
}

#[cfg(test)]
impl BrokerPreparationCustody {
    pub(crate) fn state(&self) -> &HostRunState {
        &self.state
    }
    pub(crate) fn project_binding(&self) -> (&Path, &str, &VolumeName, HostIdentity) {
        self.project.binding()
    }
    pub(crate) fn project_allows_fixed_fixture(&self) -> bool {
        self.project.fixed_scope
    }
    pub(crate) fn matches_current_plan(&self) -> bool {
        self.project.verify()
            && matches_active_plan(
                &self.process_home,
                &self.snapshot,
                &self.names,
                &self.planned_controls,
            )
    }
    pub(crate) fn closing(&self) -> bool {
        self.controls.materialized_closing()
    }
    pub(crate) fn begin_fixed_fixture_barrier(
        &mut self,
        gate: &crate::worktree_trust::transition::TransitionGate,
        mut validate_selection: impl FnMut(bool) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.controls.begin_fixed_fixture_barrier(gate, || {
            validate_selection(
                self.project.verify()
                    && matches_active_plan(
                        &self.process_home,
                        &self.snapshot,
                        &self.names,
                        &self.planned_controls,
                    ),
            )
        })
    }
    pub(crate) fn prepare_fixed_runtime_entry(
        &mut self,
        gate: &crate::worktree_trust::transition::TransitionGate,
        mut validate: impl FnMut(bool, &HostRunState) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.controls.prepare_fixed_runtime_entry(gate, || {
            validate(
                self.project.fixed_scope
                    && self.project.verify()
                    && matches_active_plan(
                        &self.process_home,
                        &self.snapshot,
                        &self.names,
                        &self.planned_controls,
                    ),
                &self.state,
            )
        })
    }
    pub(crate) fn client_no_dispatch_closing(&self) -> bool {
        self.controls.client_no_dispatch_closing()
    }
    pub(crate) fn finish_barrier_without_dispatch(
        &mut self,
        gate: &crate::worktree_trust::transition::TransitionGate,
    ) -> Result<
        crate::worktree_trust::admission::SettlementOutcome,
        crate::worktree_trust::admission::SettlementError,
    > {
        self.controls.finish_fixture_without_dispatch(gate)
    }
    pub(crate) fn finish(
        &mut self,
        gate: &crate::worktree_trust::transition::TransitionGate,
    ) -> Result<
        crate::worktree_trust::admission::SettlementOutcome,
        crate::worktree_trust::admission::SettlementError,
    > {
        self.controls.finish_preparation_only(gate)
    }
}

#[cfg(test)]
struct ActiveTransferFailure {
    error: PreflightError,
    retained: Box<ActiveStatePreparation>,
}

#[cfg(test)]
fn matches_active_plan(
    process_home: &OsString,
    snapshot: &HostDockerSnapshot,
    names: &crate::docker::CandidateSelection,
    planned_controls: &[PathBuf],
) -> bool {
    env::var_os("HOME").as_ref() == Some(process_home)
        && snapshot.select_names().is_ok_and(|current| {
            &current == names
                && active_state_control_names(Path::new(process_home), &current)
                    .is_ok_and(|controls| controls == planned_controls)
        })
}

#[cfg(test)]
impl ActiveStatePreparation {
    fn into_managed_no_client(
        mut self,
        shutdown: crate::lifecycle::Shutdown,
        limits: crate::lifecycle::Limits,
    ) -> Result<crate::docker::PreparedManagedDocker, ActiveTransferFailure> {
        let failure = |error, retained| ActiveTransferFailure {
            error,
            retained: Box::new(retained),
        };
        let initialization =
            match crate::docker::ManagedInitialization::prepare_no_client(limits, shutdown) {
                Ok(initialization) => initialization,
                Err(error) => return Err(failure(error, self)),
            };
        if self.state.is_none()
            || self.verify_discovered_selection().is_err()
            || self.controls.verify_materialized(&self.gate).is_err()
        {
            return Err(failure(PreflightError::WorktreeAdmission, self));
        }
        // Validation and all non-spawning initialization are complete. Move
        // the original gate, proof and both claims; never freeze them again.
        let Self {
            gate,
            project,
            controls,
            process_home,
            snapshot,
            names,
            planned_controls,
            plan_invalidated: _,
            state,
            selection,
        } = self;
        let custody = BrokerPreparationCustody {
            controls,
            project,
            process_home,
            snapshot,
            names,
            planned_controls,
            state: state.expect("validated preparation state"),
        };
        Ok(crate::docker::PreparedManagedDocker::new(
            initialization,
            gate,
            selection.expect("validated frozen selection"),
            custody,
        ))
    }

    fn discover_read_only(&mut self) -> Result<crate::docker::DockerSelection, HostError> {
        self.discover_prepared(false)
    }

    fn discover_prepared(
        &mut self,
        allow_generated: bool,
    ) -> Result<crate::docker::DockerSelection, HostError> {
        let unavailable = || HostError::WorktreeAdmission(PreflightError::WorktreeAdmission);
        if self.state.is_none() || self.plan_invalidated {
            return Err(unavailable());
        }
        self.controls
            .begin_discovery(&self.gate)
            .map_err(|_| unavailable())?;
        let result = (|| {
            if !self.matches_current_plan() {
                return Err(unavailable());
            }
            let mut proof = self
                .snapshot
                .discover_prepared_under(
                    &self.gate,
                    &mut self.controls,
                    &self.names,
                    allow_generated,
                )
                .map_err(|error| match error {
                    PreflightError::WorktreeAdmission => HostError::WorktreeAdmission(error),
                    _ => HostError::Docker,
                })?;
            if !self.matches_current_plan() {
                return Err(unavailable());
            }
            proof.verify().map_err(|_| HostError::Docker)?;
            let required = self.names.control_names().map_err(|_| unavailable())?;
            self.controls
                .mark_discovered(&self.gate, &required)
                .map_err(|_| unavailable())?;
            Ok(proof)
        })();
        match result {
            Ok(proof) => {
                let selection = proof.selection();
                self.selection = Some(proof);
                Ok(selection)
            }
            Err(error) => {
                self.controls.abandon_discovery();
                Err(error)
            }
        }
    }

    fn verify_discovered_selection(&mut self) -> Result<(), HostError> {
        if !self.matches_current_plan() {
            return Err(HostError::WorktreeAdmission(
                PreflightError::WorktreeAdmission,
            ));
        }
        self.selection
            .as_mut()
            .ok_or(HostError::Docker)?
            .verify()
            .map_err(|_| HostError::Docker)
    }

    fn publish_materialized_controls(&mut self) -> Result<String, HostError> {
        let unavailable = || HostError::WorktreeAdmission(PreflightError::WorktreeAdmission);
        self.verify_discovered_selection()?;
        let claim = self
            .controls
            .publish_materialized(&self.gate)
            .map_err(|_| unavailable())?;
        self.verify_discovered_selection()?;
        self.controls
            .verify_materialized(&self.gate)
            .map_err(|_| unavailable())?;
        Ok(claim)
    }

    fn finish_preparation_only(
        &mut self,
    ) -> Result<
        crate::worktree_trust::admission::SettlementOutcome,
        crate::worktree_trust::admission::SettlementError,
    > {
        if !self.controls.materialized_closing() {
            self.verify_discovered_selection().map_err(|_| {
                std::io::Error::other("materialized broker closure is not confirmed")
            })?;
        }
        self.controls.finish_preparation_only(&self.gate)
    }

    fn finish_discovery_only(
        &mut self,
    ) -> Result<
        crate::worktree_trust::admission::SettlementOutcome,
        crate::worktree_trust::admission::SettlementError,
    > {
        if !self.controls.discovery_closing() {
            self.verify_discovered_selection()
                .map_err(|_| std::io::Error::other("broker discovery closure is not confirmed"))?;
        }
        self.controls.finish_discovery_only()
    }

    fn matches_current_plan(&mut self) -> bool {
        if self.plan_invalidated {
            return false;
        }
        let matches = self.project.verify()
            && matches_active_plan(
                &self.process_home,
                &self.snapshot,
                &self.names,
                &self.planned_controls,
            );
        if !matches {
            // A pre-proof observation is also irreversible. Restoring the
            // names may permit exact local closure, never fresh discovery.
            self.plan_invalidated = true;
            if let Some(proof) = self.selection.as_mut() {
                proof.invalidate();
            }
        }
        matches
    }
}

#[cfg(test)]
struct ActivePrepareFailure {
    error: HostError,
    retained: Option<Box<ActiveStatePreparation>>,
}

impl HostInputs {
    #[cfg(test)]
    fn prepare_active_state_only(
        grant: HostGrant,
        workspace: PathBuf,
        pithos: Vec<u8>,
        mut snapshot: HostDockerSnapshot,
        gate: crate::worktree_trust::transition::TransitionGate,
        after_reservation: impl FnOnce(&ActiveStatePreparation),
    ) -> Result<ActiveStatePreparation, ActivePrepareFailure> {
        use crate::worktree_trust::admission::AdmissionTxn;
        let empty = |error| ActivePrepareFailure {
            error,
            retained: None,
        };
        let unavailable = || HostError::WorktreeAdmission(PreflightError::WorktreeAdmission);
        if grant != HostGrant::managed_pi_run() {
            return Err(empty(HostError::Grant));
        }
        let process_home = env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or_else(|| empty(HostError::Directory))?;
        let home = PathBuf::from(&process_home);
        if snapshot.home.as_ref() != Some(&process_home) || !trusted_directory(&home, false) {
            return Err(empty(HostError::Directory));
        }
        let project =
            PreparedProjectSelection::capture(grant, &workspace, &pithos).map_err(empty)?;
        let layout = super::state::HostStateLayout::for_home(&home);
        snapshot.broker_config = Some(layout.config.clone());
        let names = snapshot
            .select_names()
            .map_err(|_| empty(HostError::Docker))?;
        let planned_controls = active_state_control_names(&home, &names).map_err(empty)?;
        let owner = AdmissionTxn::open_active(&gate)
            .and_then(|txn| txn.reserve_broker_controls(&planned_controls))
            .map_err(|_| empty(unavailable()))?;
        let mut prepared = ActiveStatePreparation {
            gate,
            project,
            controls: owner,
            process_home,
            snapshot,
            names,
            planned_controls,
            plan_invalidated: false,
            state: None,
            selection: None,
        };
        after_reservation(&prepared);
        // Neither an earlier candidate scan nor a reservation alone proves the
        // current selection. Recheck the same snapshot and the actual HOME.
        if !prepared.matches_current_plan() {
            return Err(ActivePrepareFailure {
                error: unavailable(),
                retained: Some(Box::new(prepared)),
            });
        }
        match HostRunState::provision_active(
            &home,
            &workspace,
            &prepared.gate,
            &mut prepared.controls,
        ) {
            Ok(state) => prepared.state = Some(state),
            Err(_) => {
                return Err(ActivePrepareFailure {
                    error: HostError::Directory,
                    retained: Some(Box::new(prepared)),
                });
            }
        }
        if !prepared.matches_current_plan() {
            return Err(ActivePrepareFailure {
                error: unavailable(),
                retained: Some(Box::new(prepared)),
            });
        }
        Ok(prepared)
    }

    /// Prepare host-only selections without querying Docker, installing signals,
    /// or activating the CLI. Environment is captured only after grant approval.
    pub fn prepare(
        grant: HostGrant,
        workspace: PathBuf,
        pithos: Vec<u8>,
    ) -> Result<ValidatedHostInputs, HostError> {
        Self::prepare_inner(grant, workspace, pithos, |home| HostDockerSnapshot {
            path: env::var_os("PATH"),
            docker_host: env::var_os("DOCKER_HOST"),
            docker_context: env::var_os("DOCKER_CONTEXT"),
            docker_config: env::var_os("DOCKER_CONFIG"),
            home: Some(home),
            broker_config: None,
        })
    }

    /// Offline test seam: the selection snapshot is caller supplied, but HOME
    /// must still equal the canonical trusted process HOME used by home leases.
    pub fn prepare_with_snapshot(
        grant: HostGrant,
        workspace: PathBuf,
        pithos: Vec<u8>,
        snapshot: HostDockerSnapshot,
    ) -> Result<ValidatedHostInputs, HostError> {
        Self::prepare_inner(grant, workspace, pithos, |_| snapshot)
    }

    fn prepare_inner(
        grant: HostGrant,
        workspace: PathBuf,
        pithos: Vec<u8>,
        capture: impl FnOnce(OsString) -> HostDockerSnapshot,
    ) -> Result<ValidatedHostInputs, HostError> {
        if !grant.permits(Action::Status) || !grant.permits(Action::Run) {
            return Err(HostError::Grant);
        }
        // Read HOME once. Never allow a test snapshot to redirect the lease root.
        let process_home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .ok_or(HostError::Directory)?;
        let snapshot = capture(process_home.clone());
        Self::prepare_captured(
            workspace,
            pithos,
            process_home,
            snapshot,
            crate::worktree_trust::transition::TransitionGate::enter_inactive_launch,
        )
    }

    fn prepare_captured(
        workspace: PathBuf,
        pithos: Vec<u8>,
        process_home: OsString,
        mut snapshot: HostDockerSnapshot,
        enter_gate: impl FnOnce() -> std::io::Result<crate::worktree_trust::transition::TransitionGate>,
    ) -> Result<ValidatedHostInputs, HostError> {
        let home = PathBuf::from(&process_home);
        if snapshot.home.as_ref() != Some(&process_home) || !trusted_directory(&home, false) {
            return Err(HostError::Directory);
        }
        // Project restrictions and effective identity precede any state write.
        let _ = validate_project(&workspace, &pithos)?;
        let transition = enter_gate()
            .map_err(|_| HostError::WorktreeAdmission(PreflightError::WorktreeAdmission))?;
        transition
            .verify_inactive()
            .map_err(|_| HostError::WorktreeAdmission(PreflightError::WorktreeAdmission))?;
        let state = HostRunState::provision_under(&home, &workspace, &transition)
            .map_err(|_| HostError::Directory)?;
        snapshot.broker_config = Some(state.config.clone());
        let selection = snapshot
            .discover_under(&transition)
            .map_err(|error| match error {
                PreflightError::WorktreeAdmission => HostError::WorktreeAdmission(error),
                _ => HostError::Docker,
            })?;
        let mut prepared = Self {
            workspace,
            pithos,
            executable: selection.executable,
            socket: selection.socket,
            config: selection.config,
            stage_root: state.stage_root,
            run_directory: state.run_directory,
            manifest_directory: state.manifest_directory,
            lease_root: state.lease_root,
            run_id: state.run_id,
            command: Vec::new(),
            interactive_limits: InteractiveLimits::default(),
        }
        .validate_with_home(&home)?;
        prepared.transition = Some(transition);
        Ok(prepared)
    }

    /// Validate the raw project bytes and existing host paths before signals,
    /// Docker queries, lease creation or any file write. No path is repaired.
    pub fn validate(self) -> Result<ValidatedHostInputs, HostError> {
        let home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or(HostError::Directory)?;
        self.validate_with_home(&home)
    }

    fn validate_with_home(self, home: &Path) -> Result<ValidatedHostInputs, HostError> {
        // Retain the input field for callers, but never accept an alternate
        // container command: the coordinator launches only the baked Pi argv.
        if !self.command.is_empty() {
            return Err(HostError::Command);
        }
        if self.run_id.is_empty()
            || self.run_id.len() > 64
            || !self.run_id.as_bytes()[0].is_ascii_alphanumeric()
            || !self
                .run_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(HostError::RunId);
        }
        let (yaml, identity, project) = validate_project(&self.workspace, &self.pithos)?;
        // LegacyHomeUse::acquire_current derives this exact path from HOME.
        // A different private directory would evade its live holder and debt.
        if !lease_root_matches_home(&self.lease_root, home) {
            return Err(HostError::Directory);
        }
        let volume =
            VolumeName::new(&format!("pithos-home-{project}")).map_err(|_| HostError::Volume)?;
        for dir in [
            &self.stage_root,
            &self.run_directory,
            &self.manifest_directory,
            &self.lease_root,
        ] {
            if !trusted_directory(dir, true)
                || dir.starts_with(&self.workspace)
                || self.workspace.starts_with(dir)
            {
                return Err(HostError::Directory);
            }
        }
        let sessions = config::session_storage(&yaml).map_err(|_| HostError::Config)?;
        let browser = BrowserSelection::Disabled;
        let postgres = config::postgres_config(&yaml).map_err(|_| HostError::Config)?;
        let env = config::env_config(&yaml).map_err(|_| HostError::Config)?;
        Ok(ValidatedHostInputs {
            input: self,
            yaml,
            identity,
            project,
            volume,
            sessions,
            browser,
            postgres,
            env,
            progress: None,
            transition: None,
        })
    }
}

impl ValidatedHostInputs {
    /// Select the browser before startup; this cannot toggle a running session.
    pub fn with_browser(mut self, browser: BrowserSelection) -> Self {
        self.browser = browser;
        self
    }

    /// The fixed Pi launch argv; project-stored sessions go to the workspace.
    pub fn pi_command(&self) -> Vec<String> {
        let mut command: Vec<String> = PI_LAUNCH_ARGV.iter().map(|arg| (*arg).into()).collect();
        if self.sessions == SessionStorage::Project {
            let workspace = &self.input.workspace;
            let sessions = crate::sessions::directory_for_cwd(
                &workspace.join(".pi/sessions"),
                workspace.to_str().expect("validated UTF-8 workspace"),
            );
            command.extend([
                "--session-dir".into(),
                sessions.to_string_lossy().into_owned(),
            ]);
        }
        if self.browser.mode().is_some() {
            command.extend(["--skill".into(), BROWSER_SKILL.into()]);
        }
        command
    }

    /// Report each startup step before it begins.
    pub fn with_progress(mut self, progress: impl FnMut(StartStep) + 'static) -> Self {
        self.progress = Some(Box::new(progress));
        self
    }

    pub fn project(&self) -> &str {
        &self.project
    }
    pub fn volume(&self) -> &VolumeName {
        &self.volume
    }

    /// Production chooses only a platform-specific container-reachable endpoint.
    pub fn start(self, grant: HostGrant) -> Result<HostCoordinator, HostFailure> {
        self.start_inner(grant, None)
    }

    /// Library-only offline test entry: listener is caller-bound loopback and
    /// does not represent container reachability or production admission.
    pub fn start_offline(
        self,
        grant: HostGrant,
        endpoint: BrokerEndpoint,
    ) -> Result<HostCoordinator, HostFailure> {
        if endpoint.host_access() != HostAccess::Offline {
            return Err(HostFailure::empty(HostError::Endpoint));
        }
        self.start_inner(grant, Some(endpoint))
    }

    fn start_inner(
        mut self,
        grant: HostGrant,
        offline: Option<BrokerEndpoint>,
    ) -> Result<HostCoordinator, HostFailure> {
        // This owner may build images and reconcile resources, so reject read-only
        // authority before consuming the process-wide signal slot or touching Docker.
        if !grant.permits(Action::Status) || !grant.permits(Action::Run) {
            return Err(HostFailure::empty(HostError::Grant));
        }
        // Service containers need the workspace grant.
        if self.postgres.is_some() && !grant.permits(Action::Build) {
            return Err(HostFailure::empty(HostError::Grant));
        }
        // Preparation can outlive HOME. LegacyHomeUse reads the current HOME,
        // so a stale root must fail before consuming signals or querying Docker.
        if !lease_root_matches_current_home(&self.input.lease_root) {
            return Err(HostFailure::empty(HostError::Directory));
        }
        // Keep the preparation fence through adapter construction and runtime
        // cleanup. Directly validated inputs have not yet made host mutations.
        let transition = match self.transition.take() {
            Some(transition) => transition,
            None => crate::worktree_trust::transition::TransitionGate::enter_inactive_launch()
                .map_err(|_| {
                    HostFailure::empty(HostError::WorktreeAdmission(
                        PreflightError::WorktreeAdmission,
                    ))
                })?,
        };
        transition.verify_inactive().map_err(|_| {
            HostFailure::empty(HostError::WorktreeAdmission(
                PreflightError::WorktreeAdmission,
            ))
        })?;
        // Guard host control state even when no search credential is configured.
        crate::web_search::guard_mounts([&self.input.workspace])
            .map_err(|error| HostFailure::empty(error.into()))?;
        let web_config =
            crate::web_search::WebConfig::load([&self.input.workspace, &self.input.run_directory])
                .map_err(|error| HostFailure::empty(error.into()))?;
        // Install before constructing/querying Docker; one shared cancellation
        // token is transferred into the adapter and then into the runtime.
        let shutdown = Shutdown::new();
        let signals = SignalGuard::install(shutdown.clone())
            .map_err(|_| HostFailure::empty(HostError::Signals))?;
        let socket = match self.input.socket.to_str() {
            Some(socket) => socket,
            None => return Err(HostFailure::with_signals(HostError::Docker, signals)),
        };
        let mut docker = match ManagedDocker::new_under(
            &self.input.executable,
            &format!("unix://{socket}"),
            &self.input.config,
            shutdown,
            transition,
        ) {
            Ok(docker) => docker,
            Err(error @ PreflightError::WorktreeAdmission) => {
                return Err(HostFailure::with_signals(
                    HostError::WorktreeAdmission(error),
                    signals,
                ));
            }
            Err(_) => return Err(HostFailure::with_signals(HostError::Docker, signals)),
        };
        let mut progress = self.progress.take().unwrap_or_else(|| Box::new(|_| {}));
        progress(StartStep::PiImage);
        let image = match docker.ensure_identity_image_with_browser(
            &self.yaml,
            &self.input.pithos,
            self.identity,
            &self.input.workspace,
            &self.input.stage_root,
            self.browser.client_layer(),
        ) {
            Ok(image) => image,
            Err(error) => {
                let error = HostError::Image(ImageKind::Pi, error);
                return Err(HostFailure::prelease(error, signals, docker));
            }
        };
        let browser = if let Some(mode) = self
            .browser
            .mode()
            .filter(|mode| !mode.uses_sidecar_image())
        {
            Some(RuntimeBrowser { image: None, mode })
        } else if let Some(mode) = self.browser.mode() {
            progress(StartStep::BrowserImage);
            match docker.ensure_browser_image(
                self.identity,
                &self.input.workspace,
                &self.input.stage_root,
            ) {
                Ok(image) => Some(RuntimeBrowser {
                    image: Some(image),
                    mode,
                }),
                Err(error) => {
                    let error = HostError::Image(ImageKind::Browser, error);
                    return Err(HostFailure::prelease(error, signals, docker));
                }
            }
        } else {
            None
        };
        let postgres = match &self.postgres {
            None => None,
            Some(config) => {
                progress(StartStep::PostgresImage);
                match docker.ensure_postgres_image(
                    &config.version,
                    &self.input.workspace,
                    &self.input.stage_root,
                ) {
                    Ok(image) => Some(RuntimePostgres {
                        image,
                        database: config.database.clone(),
                        max_connections: config.max_connections,
                    }),
                    Err(error) => {
                        let error = HostError::Image(ImageKind::Postgres, error);
                        return Err(HostFailure::prelease(error, signals, docker));
                    }
                }
            }
        };
        let endpoint = match offline {
            Some(endpoint) => endpoint,
            None => {
                #[cfg(target_os = "linux")]
                let result = BrokerEndpoint::linux(&mut docker);
                #[cfg(target_os = "macos")]
                let result = BrokerEndpoint::docker_desktop();
                match result {
                    Ok(endpoint) => endpoint,
                    Err(_) => {
                        return Err(HostFailure::prelease(HostError::Endpoint, signals, docker));
                    }
                }
            }
        };
        // Image/endpoint work may have taken time; refuse a HOME switch before
        // the runtime takes the broker lease or admits Pi. Keep the Docker and
        // signal owners for explicit prelease settlement on this path.
        if !lease_root_matches_current_home(&self.input.lease_root) {
            return Err(HostFailure::prelease(HostError::Directory, signals, docker));
        }
        let command = self.pi_command();
        // Same host folder, .gitignore and writability check as legacy runs.
        if self.sessions == SessionStorage::Project
            && crate::sessions::prepare(&self.input.workspace).is_err()
        {
            return Err(HostFailure::prelease(HostError::Workspace, signals, docker));
        }
        let setup = RuntimeSetup {
            executable: self.input.executable,
            socket: self.input.socket,
            config: self.input.config,
            run_directory: self.input.run_directory,
            manifest_directory: self.input.manifest_directory,
            lease_root: self.input.lease_root,
            run_id: self.input.run_id,
            volume: self.volume,
            image,
            identity: self.identity,
            workspace: self.input.workspace,
            command,
            interactive_limits: self.input.interactive_limits,
            browser,
            stage_root: Some(self.input.stage_root),
            extensions: Some(crate::extensions::manifest(&self.yaml)).filter(|m| !m.is_empty()),
            postgres,
            env: self.env,
            host_ports: crate::config::host_access(&self.yaml)
                .map(|access| access.ports)
                .unwrap_or_default(),
        };
        let mut runtime = match BrokerRuntime::begin_with_docker(grant, endpoint, setup, docker) {
            Ok(runtime) => runtime,
            Err(failure) => return Err(HostFailure::from_runtime(signals, failure)),
        };
        runtime.configure_web_search(web_config);
        if runtime.home_debt_cleared() > 0 {
            progress(StartStep::ClearedHomeLock);
        }
        if let Err(error) = runtime.admit_and_start_pi_with(&mut *progress) {
            return Err(HostFailure {
                error: HostError::Runtime(error),
                signals: Some(signals),
                prelease_docker: None,
                recovery: Some(Box::new(runtime)),
            });
        }
        Ok(HostCoordinator { runtime, signals })
    }
}

/// On any post-install construction failure, retain this owner. If recovery is
/// present, poll it; otherwise poll prelease_docker while it has a child. Keep
/// signals installed through settlement. No Drop-based cleanup is promised.
pub struct HostFailure {
    pub error: HostError,
    pub signals: Option<SignalGuard>,
    pub prelease_docker: Option<Box<ManagedDocker>>,
    pub recovery: Option<Box<BrokerRuntime>>,
}

impl HostFailure {
    fn empty(error: HostError) -> Self {
        Self {
            error,
            signals: None,
            prelease_docker: None,
            recovery: None,
        }
    }
    fn with_signals(error: HostError, signals: SignalGuard) -> Self {
        Self {
            error,
            signals: Some(signals),
            prelease_docker: None,
            recovery: None,
        }
    }
    fn prelease(error: HostError, signals: SignalGuard, docker: ManagedDocker) -> Self {
        Self {
            error,
            signals: Some(signals),
            prelease_docker: Some(Box::new(docker)),
            recovery: None,
        }
    }
    fn from_runtime(signals: SignalGuard, failure: RuntimeBuildFailure) -> Self {
        Self {
            error: HostError::Runtime(failure.error),
            signals: Some(signals),
            prelease_docker: failure.prelease_docker,
            recovery: failure.recovery,
        }
    }

    /// Poll the actual retained owner. RecoveryRequired is not settlement.
    pub fn poll_cleanup(&mut self) -> RuntimePoll {
        if let Some(runtime) = self.recovery.as_mut() {
            return runtime.poll_cleanup();
        }
        if let Some(docker) = self.prelease_docker.as_mut() {
            docker.shutdown_token().request(ShutdownReason::Requested);
            return match docker.poll_child() {
                PreflightChildState::Idle | PreflightChildState::Settled if !docker.has_child() => {
                    RuntimePoll::Complete
                }
                PreflightChildState::Unresolved => RuntimePoll::RecoveryRequired,
                _ => RuntimePoll::Running,
            };
        }
        RuntimePoll::Complete
    }
}

/// Owns the signal guard through the connected runtime's terminal cleanup.
pub struct HostCoordinator {
    runtime: BrokerRuntime,
    signals: SignalGuard,
}

impl HostCoordinator {
    pub fn poll(&mut self) -> Result<RuntimePoll, RuntimeError> {
        self.runtime.poll()
    }
    pub fn request_shutdown(&mut self, reason: ShutdownReason) -> RuntimePoll {
        self.runtime.request_shutdown(reason)
    }
    pub fn poll_cleanup(&mut self) -> RuntimePoll {
        self.runtime.poll_cleanup()
    }
    pub fn run_until_terminal(&mut self, interval: Duration) -> RuntimePoll {
        self.runtime.run_until_terminal(interval)
    }
    /// Only a completely reconciled run has a publishable exit code.
    pub fn terminal_exit_code(&self) -> Option<u8> {
        self.runtime.terminal_exit_code()
    }
    /// Explicitly close signals after completion. Returns `Ok(false)` while
    /// cleanup is outstanding; the guard stays installed in that case.
    pub fn close_signals(&mut self) -> Result<bool, crate::lifecycle::SignalError> {
        if self.runtime.phase() != super::runtime::RuntimePhase::Complete {
            return Ok(false);
        }
        self.signals.close()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::BuildStep;

    fn fixture_route(path: &Path) -> serde_json::Value {
        let (missing, existing) = path
            .ancestors()
            .enumerate()
            .find(|(_, part)| fs::symlink_metadata(part).is_ok())
            .unwrap();
        let identities: Vec<_> = existing.ancestors().map(|part| {
            let meta = fs::symlink_metadata(part).unwrap();
            let birth = meta.created().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap();
            serde_json::json!({"dev":meta.dev(),"ino":meta.ino(),"birth_sec":birth.as_secs(),"birth_nsec":birth.subsec_nanos()})
        }).collect();
        serde_json::json!({"path":path,"missing":missing,"identities":identities})
    }

    #[test]
    fn active_host_managed_no_client_custody() {
        use crate::worktree_trust::{admission::SettlementOutcome, transition::TransitionGate};
        use std::os::unix::{fs::PermissionsExt, fs::symlink, net::UnixListener};
        const MODE: &str = "PITHOS_ACTIVE_HOST_CUSTODY_FIXTURE";
        if std::env::var_os(MODE).is_none() {
            for mode in [
                "default",
                "explicit",
                "invalid-limits",
                "discovery-only",
                "missing-receipt",
                "terminal-sync",
                "deletion-sync",
                "receipt-sync",
                "changed-config",
                "plan-drift",
                "project-drift",
                "project-before-discovery",
                "unsupported-project",
                "runtime-entry",
                "runtime-entry-unarmed",
                "runtime-entry-uncertain-barrier",
                "runtime-entry-wrong-fixture",
                "runtime-entry-cancelled",
                "runtime-entry-nonempty-manifest",
                "runtime-entry-plan-drift",
                "client-barrier",
                "client-barrier-sync",
                "client-barrier-before-write",
                "client-barrier-missing-receipt",
                "client-barrier-terminal-sync",
                "client-barrier-deletion-sync",
                "client-barrier-receipt-sync",
                "client-barrier-original-terminal-sync",
                "client-barrier-original-deletion-sync",
                "client-barrier-original-receipt-sync",
                "client-barrier-plan-drift",
                "client-barrier-released",
                "released",
            ] {
                let fixture = tempfile::tempdir().unwrap();
                let home = fixture.path().canonicalize().unwrap();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "broker::host::tests::active_host_managed_no_client_custody",
                        "--nocapture",
                    ])
                    .env_clear()
                    .env(MODE, mode)
                    .env("HOME", home)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{mode}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }
        let mode = env::var(MODE).unwrap();
        let home = PathBuf::from(env::var_os("HOME").unwrap());
        let account = home.join("account");
        let workspace = home.join("project");
        let bin = home.join("bin");
        let actual = home.join("actual");
        let earlier = home.join("earlier-bin");
        for path in [&account, &workspace, &bin, &actual, &earlier] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let generated = mode
            .starts_with("runtime-entry")
            .then(|| crate::docker::GeneratedInfoFixture::create(&home).unwrap());
        let selected_fixture = generated
            .as_ref()
            .filter(|_| mode != "runtime-entry-wrong-fixture");
        let invocation = selected_fixture.map_or_else(
            || home.join("unexpected-client"),
            |fixture| fixture.calls_path(),
        );
        let executable = if let Some(fixture) = selected_fixture {
            fixture.executable().to_owned()
        } else {
            let executable = actual.join("docker");
            fs::write(
                &executable,
                format!(
                    "#!/bin/sh\nprintf ran > '{}'\nexit 99\n",
                    invocation.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            executable
        };
        let named_executable = bin.join("docker");
        symlink(&executable, &named_executable).unwrap();
        let socket = selected_fixture.map_or_else(
            || actual.join("docker.sock"),
            |fixture| fixture.socket().to_owned(),
        );
        let _listener = selected_fixture
            .is_none()
            .then(|| UnixListener::bind(&socket).unwrap());
        let named_socket = home.join("docker.sock");
        symlink(&socket, &named_socket).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let explicit = if matches!(mode.as_str(), "explicit" | "changed-config") {
            let config = home.join("explicit-config");
            fs::create_dir(&config).unwrap();
            fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
            let file = config.join("config.json");
            fs::write(&file, b"{}").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            Some(config)
        } else {
            None
        };
        let snapshot = HostDockerSnapshot {
            path: Some(env::join_paths([&earlier, &bin]).unwrap()),
            docker_host: Some(format!("unix://{}", named_socket.display()).into()),
            home: Some(home.clone().into_os_string()),
            docker_config: explicit.as_ref().map(|path| path.clone().into_os_string()),
            ..Default::default()
        };
        let mut prepared = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            if mode == "unsupported-project" {
                b"toolchains: {}\nsessions: {storage: project}\n".to_vec()
            } else {
                b"toolchains: {}\nsessions: {storage: volume}\n".to_vec()
            },
            snapshot,
            gate,
            |_| {},
        ) {
            Ok(owner) => owner,
            Err(err) => panic!("preparation failed: {:?}", err.error),
        };
        let state = prepared.state.as_ref().unwrap();
        let run = state.run_directory.clone();
        let manifest = state.manifest_directory.clone();
        let run_id = state.run_id.clone();
        if mode == "project-before-discovery" {
            let saved = home.join("saved-project-before-discovery");
            fs::rename(&workspace, &saved).unwrap();
            assert!(!prepared.matches_current_plan());
            fs::rename(&saved, &workspace).unwrap();
            assert!(
                prepared.discover_read_only().is_err(),
                "the observed pre-discovery drift must not be cleared by restoration"
            );
            assert_eq!(
                prepared.controls.finish_provision_only().unwrap(),
                SettlementOutcome::Settled
            );
            assert!(run.is_dir() && manifest.is_dir());
            assert!(!invocation.exists());
            return;
        }
        let selected = prepared.discover_read_only().unwrap();
        let original = prepared.controls.claim().to_owned();
        if mode == "discovery-only" {
            let mut failure = match prepared.into_managed_no_client(
                crate::lifecycle::Shutdown::new(),
                ManagedDocker::default_limits(),
            ) {
                Ok(_) => panic!("discovery alone cannot transfer"),
                Err(failure) => failure,
            };
            assert_eq!(failure.error, PreflightError::WorktreeAdmission);
            assert_eq!(failure.retained.controls.claim(), original);
            assert_eq!(
                failure.retained.finish_discovery_only().unwrap(),
                SettlementOutcome::Settled
            );
            assert!(!invocation.exists());
            return;
        }
        let companion = prepared.publish_materialized_controls().unwrap();
        let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
        let claims = [original, companion];
        let before: Vec<_> = claims
            .iter()
            .map(|claim| fs::read(uses.join(claim)).unwrap())
            .collect();
        let receipts = uses.join("receipts");
        let companion_receipt = receipts.join(&claims[1]);
        if matches!(mode.as_str(), "invalid-limits" | "missing-receipt") {
            let mut limits = ManagedDocker::default_limits();
            if mode == "invalid-limits" {
                limits.runtime = std::time::Duration::ZERO;
            } else {
                fs::remove_file(&companion_receipt).unwrap();
            }
            let failure =
                match prepared.into_managed_no_client(crate::lifecycle::Shutdown::new(), limits) {
                    Ok(_) => panic!("{mode} must refuse transfer"),
                    Err(failure) => failure,
                };
            assert_eq!(
                failure.error,
                if mode == "invalid-limits" {
                    PreflightError::InvalidLimits
                } else {
                    PreflightError::WorktreeAdmission
                }
            );
            prepared = *failure.retained;
            assert_eq!(prepared.controls.claim(), claims[0]);
            for (claim, expected) in claims.iter().zip(&before) {
                assert_eq!(fs::read(uses.join(claim)).unwrap(), *expected);
            }
            assert!(TransitionGate::transition_fixture(&account).is_err());
            if mode == "missing-receipt" {
                fs::write(&companion_receipt, b"broker-controls-prepared-v1\n").unwrap();
                fs::set_permissions(&companion_receipt, fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        let shutdown = crate::lifecycle::Shutdown::new();
        if mode == "runtime-entry-cancelled" {
            shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        }
        let mut managed = match prepared
            .into_managed_no_client(shutdown, ManagedDocker::default_limits())
        {
            Ok(owner) => owner,
            Err(failure) => {
                assert_eq!(failure.retained.controls.claim(), claims[0]);
                panic!(
                    "qualified preparation must transfer to actual managed no-client owner: {:?}",
                    failure.error
                )
            }
        };
        assert_eq!(managed.selection(), selected);
        assert_eq!(managed.state().run_directory, run);
        assert_eq!(managed.state().manifest_directory, manifest);
        assert_eq!(managed.state().run_id, run_id);
        let (bound_workspace, bound_project, bound_volume, bound_identity) =
            managed.project_binding();
        assert_eq!(bound_workspace, workspace);
        assert_eq!(bound_project, "project");
        assert_eq!(bound_volume.as_str(), "pithos-home-project");
        assert_eq!(bound_identity, HostIdentity::effective().unwrap());
        if let Some(config) = explicit.as_ref() {
            assert_eq!(&managed.selection().config, config);
            assert_ne!(&managed.state().config, config);
        }
        assert_eq!(
            fs::read(receipts.join(&claims[0])).unwrap(),
            b"broker-controls-open-v1\n"
        );
        assert_eq!(
            fs::read(&companion_receipt).unwrap(),
            b"broker-controls-prepared-v1\n"
        );
        for (claim, expected) in claims.iter().zip(&before) {
            let path = uses.join(claim);
            assert_eq!(fs::read(&path).unwrap(), *expected);
            let contender = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            assert_eq!(
                fs2::FileExt::try_lock_exclusive(&contender)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::WouldBlock,
                "same live marker lease survives transfer"
            );
        }
        assert!(TransitionGate::transition_fixture(&account).is_err());
        assert!(
            managed.finish_barrier_without_dispatch().is_err(),
            "no barrier attempt cannot supply barrier closure"
        );
        if mode.starts_with("runtime-entry") {
            if mode == "runtime-entry-uncertain-barrier" {
                crate::worktree_trust::fail_next_publication_sync();
                assert!(managed.begin_fixed_fixture_barrier().is_err());
            } else if mode != "runtime-entry-unarmed" {
                managed.begin_fixed_fixture_barrier().unwrap();
            }
            if mode == "runtime-entry-nonempty-manifest" {
                fs::write(manifest.join("prior-fixture"), b"retained evidence").unwrap();
            }
            if mode == "runtime-entry-plan-drift" {
                symlink(&executable, earlier.join("docker")).unwrap();
            }
            let endpoint = || {
                BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                    .unwrap()
            };
            let fixture = generated.unwrap();
            let fixture_calls = fixture.calls_path();
            let listen = endpoint();
            let address = listen.local_addr();
            let result = BrokerRuntime::prepare_fixed_fixture_entry(managed, listen, fixture);
            if mode != "runtime-entry" {
                assert!(
                    std::net::TcpListener::bind(address).is_ok(),
                    "entry refusal must close the exact listener"
                );
                let mut failure = match result {
                    Ok(_) => panic!("{mode}: entry must refuse"),
                    Err(failure) => failure,
                };
                assert_eq!(failure.error, PreflightError::WorktreeAdmission);
                assert_eq!(failure.prepared.project_binding().0, workspace);
                for (claim, expected) in claims.iter().zip(&before) {
                    assert_eq!(fs::read(uses.join(claim)).unwrap(), *expected);
                }
                assert!(TransitionGate::transition_fixture(&account).is_err());
                assert_eq!(fs::read_dir(&run).unwrap().count(), 0);
                if mode == "runtime-entry-nonempty-manifest" {
                    assert_eq!(
                        fs::read(manifest.join("prior-fixture")).unwrap(),
                        b"retained evidence"
                    );
                    fs::remove_file(manifest.join("prior-fixture")).unwrap();
                    failure = match BrokerRuntime::prepare_fixed_fixture_entry(
                        *failure.prepared,
                        endpoint(),
                        *failure.fixture,
                    ) {
                        Ok(_) => panic!("restored state cannot replay an attempted entry"),
                        Err(failure) => failure,
                    };
                }
                assert_eq!(fs::read_dir(&manifest).unwrap().count(), 0);
                if mode == "runtime-entry-plan-drift" {
                    fs::remove_file(earlier.join("docker")).unwrap();
                    assert!(failure.prepared.finish_barrier_without_dispatch().is_err());
                    assert!(claims.iter().all(|claim| uses.join(claim).exists()));
                    assert!(!invocation.exists() && !fixture_calls.exists());
                    return;
                }
                assert_eq!(
                    if mode == "runtime-entry-unarmed" {
                        failure.prepared.finish_preparation_only().unwrap()
                    } else {
                        failure.prepared.finish_barrier_without_dispatch().unwrap()
                    },
                    SettlementOutcome::Settled
                );
                assert!(!invocation.exists() && !fixture_calls.exists());
                return;
            }
            let mut entry = match result {
                Ok(entry) => entry,
                Err(failure) => panic!(
                    "qualified generated runtime entry must retain and derive the exact setup: {:?}",
                    failure.error
                ),
            };
            let setup = entry.setup();
            assert_eq!(setup.workspace, workspace);
            assert_eq!(setup.volume.as_str(), "pithos-home-project");
            assert_eq!(setup.run_directory, run);
            assert_eq!(setup.manifest_directory, manifest);
            assert_eq!(setup.run_id, run_id);
            assert_eq!(setup.executable, selected.executable);
            assert_eq!(setup.socket, selected.socket);
            assert_eq!(setup.config, selected.config);
            assert_eq!(setup.identity, HostIdentity::effective().unwrap());
            assert_eq!(setup.image.as_str(), format!("sha256:{}", "1".repeat(64)));
            assert_eq!(setup.lease_root, home.join(".pithos-home-leases"));
            assert!(
                setup.command.is_empty()
                    && setup.stage_root.is_none()
                    && setup.browser.is_none()
                    && setup.postgres.is_none()
                    && setup.env.is_none()
                    && setup.extensions.is_none()
                    && setup.host_ports.is_empty()
            );
            assert_eq!(fs::read_dir(&manifest).unwrap().count(), 0);
            assert_eq!(fs::read_dir(&run).unwrap().count(), 0);
            assert_eq!(
                entry.finish_without_dispatch().unwrap(),
                SettlementOutcome::Settled
            );
            assert!(
                std::net::TcpListener::bind(address).is_ok(),
                "no-dispatch closure must close the exact listener"
            );
            assert!(claims.iter().all(|claim| !uses.join(claim).exists()));
            assert!(!invocation.exists());
            return;
        }
        if mode == "unsupported-project" {
            assert!(managed.begin_fixed_fixture_barrier().is_err());
            assert_eq!(
                fs::read(receipts.join(&claims[0])).unwrap(),
                b"broker-controls-open-v1\n"
            );
            assert!(managed.finish_barrier_without_dispatch().is_err());
        }
        if mode.starts_with("client-barrier") {
            match mode.as_str() {
                "client-barrier-sync" => crate::worktree_trust::fail_next_publication_sync(),
                "client-barrier-before-write" => crate::worktree_trust::fail_next_replacement(),
                "client-barrier-missing-receipt" => fs::remove_file(&companion_receipt).unwrap(),
                "client-barrier-plan-drift" => {
                    symlink(&executable, earlier.join("docker")).unwrap()
                }
                _ => {}
            }
            let armed = managed.begin_fixed_fixture_barrier();
            let before_write = matches!(
                mode.as_str(),
                "client-barrier-before-write"
                    | "client-barrier-missing-receipt"
                    | "client-barrier-plan-drift"
            );
            if before_write || mode == "client-barrier-sync" {
                assert!(armed.is_err());
            } else {
                armed.expect("exact fixed-fixture pair barrier");
            }
            let barrier = format!(
                "broker-controls-client-open-v1\nscope=fixed-fixture-v1\noriginal={}\ncompanion={}\nrun={}\n",
                claims[0], claims[1], run_id
            );
            let original_receipt = receipts.join(&claims[0]);
            assert_eq!(
                fs::read(&original_receipt).unwrap(),
                if before_write {
                    b"broker-controls-open-v1\n".as_slice()
                } else {
                    barrier.as_bytes()
                }
            );
            assert!(managed.begin_fixed_fixture_barrier().is_err());
            assert!(managed.finish_preparation_only().is_err());
            assert!(claims.iter().all(|claim| uses.join(claim).exists()));
            if mode == "client-barrier-missing-receipt" {
                assert!(managed.finish_barrier_without_dispatch().is_err());
                fs::write(&companion_receipt, b"broker-controls-prepared-v1\n").unwrap();
                fs::set_permissions(&companion_receipt, fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert_eq!(
                fs::read(&companion_receipt).unwrap(),
                b"broker-controls-prepared-v1\n"
            );
            if mode == "client-barrier-plan-drift" {
                fs::remove_file(earlier.join("docker")).unwrap();
                assert!(managed.begin_fixed_fixture_barrier().is_err());
                assert!(managed.finish_barrier_without_dispatch().is_err());
                assert!(managed.finish_preparation_only().is_err());
                assert!(claims.iter().all(|claim| uses.join(claim).exists()));
                assert_eq!(
                    fs::read(original_receipt).unwrap(),
                    b"broker-controls-open-v1\n"
                );
                assert!(!invocation.exists());
                return;
            }
            if mode == "client-barrier-released" {
                drop(managed);
                let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
                crate::worktree_trust::admission::AdmissionTxn::open_active(&gate)
                    .unwrap()
                    .recover_released_prepared()
                    .unwrap();
                for (claim, expected) in claims.iter().zip(&before) {
                    assert_eq!(fs::read(uses.join(claim)).unwrap(), *expected);
                }
                assert_eq!(fs::read(original_receipt).unwrap(), barrier.as_bytes());
                assert!(!invocation.exists());
                return;
            }
            match mode.as_str() {
                "client-barrier-terminal-sync" => {
                    crate::worktree_trust::fail_next_publication_sync();
                    assert!(matches!(
                        managed.finish_barrier_without_dispatch(),
                        Err(crate::worktree_trust::admission::SettlementError::NotConfirmed(_))
                    ));
                    assert!(claims.iter().all(|claim| uses.join(claim).exists()));
                    assert_eq!(fs::read(&original_receipt).unwrap(), barrier.as_bytes());
                }
                "client-barrier-deletion-sync" => {
                    crate::worktree_trust::fail_update_after(1);
                    assert!(matches!(
                        managed.finish_barrier_without_dispatch(),
                        Err(
                            crate::worktree_trust::admission::SettlementError::DeletionUncertain(_)
                        )
                    ));
                    assert!(uses.join(&claims[0]).exists() && !uses.join(&claims[1]).exists());
                    assert_eq!(fs::read(&original_receipt).unwrap(), barrier.as_bytes());
                }
                "client-barrier-receipt-sync" => crate::worktree_trust::fail_update_after(2),
                "client-barrier-original-terminal-sync" => {
                    crate::worktree_trust::fail_publication_after(1);
                    assert!(matches!(
                        managed.finish_barrier_without_dispatch(),
                        Err(crate::worktree_trust::admission::SettlementError::NotConfirmed(_))
                    ));
                    assert!(
                        uses.join(&claims[0]).exists()
                            && !uses.join(&claims[1]).exists()
                            && !companion_receipt.exists()
                    );
                    assert_eq!(
                        fs::read(&original_receipt).unwrap(),
                        b"broker-controls-closed-v1\n"
                    );
                }
                "client-barrier-original-deletion-sync" => {
                    crate::worktree_trust::fail_update_after(3);
                    assert!(matches!(
                        managed.finish_barrier_without_dispatch(),
                        Err(
                            crate::worktree_trust::admission::SettlementError::DeletionUncertain(_)
                        )
                    ));
                    assert!(
                        claims.iter().all(|claim| !uses.join(claim).exists())
                            && !companion_receipt.exists()
                    );
                    assert_eq!(
                        fs::read(&original_receipt).unwrap(),
                        b"broker-controls-closed-v1\n"
                    );
                }
                "client-barrier-original-receipt-sync" => {
                    crate::worktree_trust::fail_update_after(4)
                }
                _ => {}
            }
            let expected = if matches!(
                mode.as_str(),
                "client-barrier-receipt-sync" | "client-barrier-original-receipt-sync"
            ) {
                SettlementOutcome::ReceiptCleanupPending
            } else {
                SettlementOutcome::Settled
            };
            assert_eq!(managed.finish_barrier_without_dispatch().unwrap(), expected);
            assert_eq!(managed.finish_barrier_without_dispatch().unwrap(), expected);
            assert!(claims.iter().all(|claim| !uses.join(claim).exists()));
            assert!(run.is_dir() && manifest.is_dir());
            assert!(!invocation.exists());
            return;
        }
        if mode == "changed-config" {
            let config = explicit.as_ref().unwrap().join("config.json");
            fs::write(&config, b"{\"auths\":{}}").unwrap();
            assert!(managed.finish_preparation_only().is_err());
            fs::write(&config, b"{}").unwrap();
            assert!(
                managed.finish_preparation_only().is_err(),
                "observed proof drift stays invalid"
            );
        }
        if mode == "plan-drift" {
            let preferred = earlier.join("docker");
            symlink(&executable, &preferred).unwrap();
            assert!(managed.finish_preparation_only().is_err());
            fs::remove_file(preferred).unwrap();
            assert!(
                managed.finish_preparation_only().is_err(),
                "restoring the same candidate plan must not clear observed drift"
            );
        }
        if mode == "project-drift" {
            let saved = home.join("saved-project");
            fs::rename(&workspace, &saved).unwrap();
            assert!(managed.finish_preparation_only().is_err());
            fs::rename(&saved, &workspace).unwrap();
            assert!(
                managed.finish_preparation_only().is_err(),
                "observed workspace identity drift stays invalid"
            );
        }
        if matches!(
            mode.as_str(),
            "changed-config" | "plan-drift" | "project-drift" | "released"
        ) {
            drop(managed);
            let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
            crate::worktree_trust::admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .recover_released_prepared()
                .unwrap();
            for (claim, expected) in claims.iter().zip(&before) {
                assert_eq!(fs::read(uses.join(claim)).unwrap(), *expected);
            }
            assert!(!invocation.exists());
            return;
        }
        match mode.as_str() {
            "terminal-sync" => {
                crate::worktree_trust::fail_next_publication_sync();
                assert!(matches!(
                    managed.finish_preparation_only(),
                    Err(crate::worktree_trust::admission::SettlementError::NotConfirmed(_))
                ));
                assert!(claims.iter().all(|claim| uses.join(claim).exists()));
            }
            "deletion-sync" => {
                crate::worktree_trust::fail_next_update_sync();
                assert!(matches!(
                    managed.finish_preparation_only(),
                    Err(crate::worktree_trust::admission::SettlementError::DeletionUncertain(_))
                ));
                assert!(uses.join(&claims[0]).exists() && !uses.join(&claims[1]).exists());
            }
            "receipt-sync" => crate::worktree_trust::fail_update_after(1),
            _ => {}
        }
        assert_eq!(
            managed.finish_preparation_only().unwrap(),
            if mode == "receipt-sync" {
                SettlementOutcome::ReceiptCleanupPending
            } else {
                SettlementOutcome::Settled
            }
        );
        assert!(claims.iter().all(|claim| !uses.join(claim).exists()));
        assert!(run.is_dir() && manifest.is_dir());
        assert_eq!(fs::read_dir(&manifest).unwrap().count(), 0);
        assert!(
            TransitionGate::transition_fixture(&account).is_err(),
            "actual owner retains original gate until dropped"
        );
        drop(managed);
        assert!(TransitionGate::transition_fixture(&account).is_ok());
        assert!(!invocation.exists());
    }

    #[test]
    fn host_preparation_holds_inactive_gate_before_any_private_state_write() {
        use crate::worktree_trust::transition::TransitionGate;
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let account = root.join("account");
        let active_account = root.join("active-account");
        let home = root.join("process-home");
        let workspace = home.join("project");
        let bin = home.join("bin");
        for path in [&account, &active_account, &home, &workspace, &bin] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let exe = bin.join("docker");
        fs::write(&exe, b"#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = home.join("docker.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let prepare = |selected_account: &Path| {
            HostInputs::prepare_captured(
                workspace.clone(),
                b"toolchains: {}\nsessions: {storage: volume}\n".to_vec(),
                home.clone().into_os_string(),
                HostDockerSnapshot {
                    path: Some(bin.clone().into_os_string()),
                    docker_host: Some(format!("unix://{}", socket.display()).into()),
                    home: Some(home.clone().into_os_string()),
                    ..Default::default()
                },
                || TransitionGate::inactive_fixture(selected_account),
            )
        };
        let exclusive = TransitionGate::transition_fixture(&account).unwrap();
        assert!(matches!(
            prepare(&account),
            Err(HostError::WorktreeAdmission(
                PreflightError::WorktreeAdmission
            ))
        ));
        assert!(
            !home.join(".pithos-broker").exists() && !home.join(".pithos-home-leases").exists()
        );
        drop(exclusive);
        let active = TransitionGate::active_fixture(&active_account).unwrap();
        assert!(matches!(
            prepare(&active_account),
            Err(HostError::WorktreeAdmission(
                PreflightError::WorktreeAdmission
            ))
        ));
        assert!(
            !home.join(".pithos-broker").exists() && !home.join(".pithos-home-leases").exists()
        );
        drop(active);
        let mut prepared = prepare(&account).unwrap();
        assert!(home.join(".pithos-broker").is_dir());
        assert!(
            TransitionGate::transition_fixture(&account).is_err(),
            "prepared inputs must retain the gate"
        );
        let transition = prepared.transition.take().unwrap();
        let docker = ManagedDocker::new_under(
            &prepared.input.executable,
            &format!("unix://{}", prepared.input.socket.display()),
            &prepared.input.config,
            Shutdown::new(),
            transition,
        )
        .unwrap();
        drop(prepared);
        assert!(
            TransitionGate::transition_fixture(&account).is_err(),
            "actual managed adapter retains the transferred gate"
        );
        drop(docker);
        assert!(TransitionGate::transition_fixture(&account).is_ok());
        let failed = HostInputs::prepare_captured(
            workspace,
            b"toolchains: {}\nsessions: {storage: volume}\n".to_vec(),
            home.clone().into_os_string(),
            HostDockerSnapshot {
                docker_context: Some("unsupported".into()),
                home: Some(home.into_os_string()),
                ..Default::default()
            },
            || TransitionGate::inactive_fixture(&account),
        );
        assert!(matches!(failed, Err(HostError::Docker)));
        assert!(
            TransitionGate::transition_fixture(&account).is_ok(),
            "selection failure must not retain an unowned gate"
        );
    }

    #[test]
    fn active_host_state_preparation_reserves_actual_selection_before_provisioning() {
        use crate::worktree_trust::{
            admission::{AdmissionTxn, EngineOrigin, SettlementOutcome},
            mounts::HostBind,
            transition::TransitionGate,
        };
        use std::os::unix::{
            fs::{PermissionsExt, symlink},
            net::UnixListener,
        };
        const MODE: &str = "PITHOS_ACTIVE_HOST_STATE_FIXTURE";
        if std::env::var_os(MODE).is_none() {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().canonicalize().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "broker::host::tests::active_host_state_preparation_reserves_actual_selection_before_provisioning", "--nocapture"]).env_clear().env(MODE, "1").env("HOME", home).output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let account = home.join("fixture-account");
        let workspace = home.join("project");
        let bin = home.join("bin");
        let actual = home.join("actual");
        for path in [&account, &workspace, &bin, &actual] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let executable = actual.join("docker");
        let invocation = home.join("unexpected-client");
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf ran > '{}'\nexit 99\n",
                invocation.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let named_executable = bin.join("docker");
        symlink(&executable, &named_executable).unwrap();
        let socket = actual.join("docker.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let named_socket = home.join("docker.sock");
        symlink(&socket, &named_socket).unwrap();
        let snapshot = || HostDockerSnapshot {
            path: Some(bin.clone().into_os_string()),
            docker_host: Some(format!("unix://{}", named_socket.display()).into()),
            home: Some(home.clone().into_os_string()),
            broker_config: Some(workspace.join("forged-config")),
            ..Default::default()
        };
        let gate = || TransitionGate::reopen_active_fixture(&account).unwrap();
        let control_gate = TransitionGate::active_fixture(&account).unwrap();
        let yaml = b"toolchains: {}\nsessions: {storage: volume}\n".to_vec();
        let origin = EngineOrigin::new([7; 32], "fixture-daemon".into()).unwrap();
        let writer = AdmissionTxn::open_active(&control_gate)
            .unwrap()
            .reserve_helper(&[HostBind::same_path(&actual)], origin.clone())
            .unwrap()
            .retain_for_cleanup();
        let writer_claim = writer.claim().to_owned();
        let failed = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            yaml.clone(),
            snapshot(),
            gate(),
            |_| panic!("conflicting writer must refuse before reserving controls"),
        ) {
            Ok(_) => panic!("existing selected-source writer must refuse before state creation"),
            Err(failure) => failure,
        };
        assert!(
            matches!(failed.error, HostError::WorktreeAdmission(_)) && failed.retained.is_none()
        );
        assert!(!home.join(".pithos-broker").exists());
        drop(writer);
        AdmissionTxn::open_active(&control_gate)
            .unwrap()
            .settle_prepared_claim(&writer_claim)
            .unwrap();
        for mode in ["denied", "forged-home"] {
            let mut input = snapshot();
            let grant = if mode == "denied" {
                HostGrant::status_only()
            } else {
                input.home = Some(account.clone().into_os_string());
                HostGrant::managed_pi_run()
            };
            let failure = match HostInputs::prepare_active_state_only(
                grant,
                workspace.clone(),
                yaml.clone(),
                input,
                gate(),
                |_| panic!("invalid inputs must refuse before reservation"),
            ) {
                Ok(_) => panic!("{mode}"),
                Err(failure) => failure,
            };
            assert!(failure.retained.is_none());
            assert!(!home.join(".pithos-broker").exists());
        }
        let intermediate = home.join("intermediate-docker");
        symlink(&executable, &intermediate).unwrap();
        fs::remove_file(&named_executable).unwrap();
        symlink(&intermediate, &named_executable).unwrap();
        let rejected = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            yaml.clone(),
            snapshot(),
            gate(),
            |_| panic!("unsupported alias route must not reserve"),
        ) {
            Ok(_) => panic!("multi-hop alias is not covered in this lane"),
            Err(failure) => failure,
        };
        assert!(matches!(rejected.error, HostError::Docker) && rejected.retained.is_none());
        assert!(!home.join(".pithos-broker").exists());
        fs::remove_file(&named_executable).unwrap();
        symlink(&executable, &named_executable).unwrap();
        let mut failed = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            yaml.clone(),
            snapshot(),
            gate(),
            |prepared| {
                let marker = account
                    .join(".pithos-worktree-admission-v1/registry/uses")
                    .join(prepared.controls.claim());
                assert_eq!(
                    fs::read(
                        marker
                            .parent()
                            .unwrap()
                            .join("receipts")
                            .join(prepared.controls.claim())
                    )
                    .unwrap(),
                    b"broker-controls-prepared-v1\n"
                );
                assert!(!home.join(".pithos-broker").exists());
                fs::remove_file(&named_executable).unwrap();
            },
        ) {
            Ok(_) => panic!("changed first candidate must refuse after reservation"),
            Err(failure) => failure,
        };
        assert!(matches!(failed.error, HostError::WorktreeAdmission(_)));
        let mut retained = failed.retained.take().unwrap();
        assert!(retained.state.is_none());
        assert!(!home.join(".pithos-broker").exists());
        assert_eq!(
            retained.controls.finish_without_use().unwrap(),
            SettlementOutcome::Settled
        );
        drop(retained);
        symlink(&executable, &named_executable).unwrap();
        let mut prepared = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            yaml.clone(),
            snapshot(),
            gate(),
            |prepared| {
                assert!(!home.join(".pithos-broker").exists());
                assert!(
                    AdmissionTxn::open_active(&prepared.gate)
                        .unwrap()
                        .reserve_helper(&[HostBind::same_path(&actual)], origin.clone())
                        .is_err()
                );
            },
        ) {
            Ok(prepared) => prepared,
            Err(failure) => panic!(
                "actual active state preparation failed: {:?}",
                failure.error
            ),
        };
        let state = prepared.state.as_ref().unwrap();
        assert_eq!(state.config, home.join(".pithos-broker/config"));
        assert!(state.run_directory.is_dir() && state.manifest_directory.is_dir());
        assert_eq!(fs::read_dir(&state.manifest_directory).unwrap().count(), 0);
        assert_eq!(prepared.names.executable, named_executable);
        assert_eq!(prepared.names.socket, named_socket);
        let claim = prepared.controls.claim().to_owned();
        let marker = account
            .join(".pithos-worktree-admission-v1/registry/uses")
            .join(&claim);
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        let controls = record["controls"].as_array().unwrap();
        for path in [
            &named_executable,
            &executable,
            &named_socket,
            &socket,
            &state.config,
            &state.config.join("config.json"),
            &home.join(".config/pithos/web"),
        ] {
            assert!(
                controls
                    .iter()
                    .any(|control| control["named"]["path"].as_str() == path.to_str()),
                "missing selected control {}",
                path.display()
            );
        }
        assert_eq!(
            fs::read(marker.parent().unwrap().join("receipts").join(&claim)).unwrap(),
            b"broker-controls-open-v1\n"
        );
        assert!(TransitionGate::transition_fixture(&account).is_err());
        assert!(
            AdmissionTxn::open_active(&prepared.gate)
                .unwrap()
                .reserve_helper(&[HostBind::same_path(&actual)], origin.clone())
                .is_err()
        );
        let run_directory = state.run_directory.clone();
        let expected = crate::docker::DockerSelection {
            executable: executable.clone(),
            socket: socket.clone(),
            config: state.config.clone(),
        };
        assert_eq!(
            prepared
                .discover_read_only()
                .expect("actual protected read-only discovery"),
            expected
        );
        assert!(prepared.controls.finish_provision_only().is_err());
        assert!(prepared.discover_read_only().is_err());
        let original = fs::read(&marker).unwrap();
        let manifest_directory = prepared.state.as_ref().unwrap().manifest_directory.clone();
        let projected_claim = prepared
            .publish_materialized_controls()
            .expect("exact materialized broker claim before any client");
        assert_ne!(claim, projected_claim);
        let projected = marker.parent().unwrap().join(&projected_claim);
        assert_eq!(fs::read(&marker).unwrap(), original);
        assert_eq!(
            fs::read(
                projected
                    .parent()
                    .unwrap()
                    .join("receipts")
                    .join(&projected_claim)
            )
            .unwrap(),
            b"broker-controls-prepared-v1\n"
        );
        let projection: serde_json::Value =
            serde_json::from_slice(&fs::read(&projected).unwrap()).unwrap();
        let mut expected_paths = std::collections::BTreeMap::new();
        for suffix in [
            ".pithos-broker",
            ".pithos-broker/config",
            ".pithos-broker/config/config.json",
            ".pithos-broker/stage",
            ".pithos-broker/runs",
            ".pithos-broker/manifest",
            ".pithos-broker/stacks",
            ".pithos-home-leases",
            ".config/pithos/web",
            ".config/pithos/worktrees",
            ".pithos-run-files",
            ".pithos-browser-runs",
            ".config/pithos/browser",
            ".docker",
        ] {
            let path = home.join(suffix);
            expected_paths.insert(path.clone(), path);
        }
        if cfg!(target_os = "macos") {
            for suffix in ["cli-plugins", "cli-plugins/docker-buildx"] {
                let path = home.join(suffix);
                expected_paths.insert(path.clone(), path);
            }
        }
        for path in [
            &run_directory,
            &manifest_directory,
            &executable,
            &socket,
            &env::current_exe().unwrap(),
        ] {
            expected_paths.insert(path.clone(), path.clone());
        }
        expected_paths.insert(named_executable.clone(), executable.clone());
        expected_paths.insert(named_socket.clone(), socket.clone());
        let expected: Vec<_> = expected_paths.iter().map(|(named,resolved)| serde_json::json!({"named":fixture_route(named),"resolved":fixture_route(resolved)})).collect();
        assert_eq!(
            projection["controls"],
            serde_json::Value::Array(expected),
            "the companion must carry the complete exact projection, not only the new run names"
        );
        for (path, moved) in [
            (&run_directory, home.join("moved-generated-run")),
            (&manifest_directory, home.join("moved-generated-manifest")),
        ] {
            fs::rename(path, &moved).unwrap();
            assert!(
                AdmissionTxn::open_active(&prepared.gate)
                    .unwrap()
                    .reserve_helper(&[HostBind::same_path(&moved)], origin.clone())
                    .is_err(),
                "materialized identity remains protected under a different name"
            );
            fs::rename(&moved, path).unwrap();
        }
        assert!(prepared.finish_discovery_only().is_err());
        assert!(prepared.publish_materialized_controls().is_err());
        crate::worktree_trust::fail_next_publication_sync();
        assert!(prepared.finish_preparation_only().is_err());
        assert!(marker.exists() && projected.exists());
        assert_eq!(
            fs::read(
                projected
                    .parent()
                    .unwrap()
                    .join("receipts")
                    .join(&projected_claim)
            )
            .unwrap(),
            b"broker-controls-not-used-v1\n"
        );
        assert_eq!(
            prepared.finish_preparation_only().unwrap(),
            SettlementOutcome::Settled
        );
        assert!(run_directory.is_dir() && manifest_directory.is_dir());
        assert!(!marker.exists() && !projected.exists());
        let final_writer = AdmissionTxn::open_active(&prepared.gate)
            .unwrap()
            .reserve_helper(&[HostBind::same_path(&actual)], origin.clone())
            .unwrap();
        let final_claim = final_writer.claim().to_owned();
        drop(final_writer);
        AdmissionTxn::open_active(&prepared.gate)
            .unwrap()
            .settle_prepared_claim(&final_claim)
            .unwrap();
        drop(prepared);
        let external_config = home.join("external-config");
        fs::create_dir(&external_config).unwrap();
        fs::set_permissions(&external_config, fs::Permissions::from_mode(0o700)).unwrap();
        let config_file = external_config.join("config.json");
        fs::write(&config_file, b"{}").unwrap();
        fs::set_permissions(&config_file, fs::Permissions::from_mode(0o600)).unwrap();
        let named_config = home.join("named-config");
        symlink(&external_config, &named_config).unwrap();
        for mode in ["valid-explicit", "invalid-content"] {
            let mut input = snapshot();
            input.docker_config = Some(named_config.clone().into_os_string());
            let mut owner = match HostInputs::prepare_active_state_only(
                HostGrant::managed_pi_run(),
                workspace.clone(),
                yaml.clone(),
                input,
                gate(),
                |_| {},
            ) {
                Ok(owner) => owner,
                Err(failure) => panic!("explicit config preparation: {:?}", failure.error),
            };
            let claim = owner.controls.claim().to_owned();
            let marker = account
                .join(".pithos-worktree-admission-v1/registry/uses")
                .join(&claim);
            if mode == "invalid-content" {
                fs::write(&config_file, b"{\"credsStore\":\"unsupported\"}").unwrap();
            }
            let before = fs::read(&config_file).unwrap();
            let discovered = owner.discover_read_only();
            if mode == "valid-explicit" {
                assert_eq!(discovered.unwrap().config, external_config);
                assert_eq!(
                    owner.finish_discovery_only().unwrap(),
                    SettlementOutcome::Settled
                );
                assert!(!marker.exists());
            } else {
                assert!(matches!(discovered, Err(HostError::Docker)));
                assert!(owner.controls.finish_without_use().is_err());
                assert!(owner.controls.finish_provision_only().is_err());
                assert!(owner.finish_discovery_only().is_err());
                assert!(marker.exists());
                assert_eq!(
                    fs::read(marker.parent().unwrap().join("receipts").join(&claim)).unwrap(),
                    b"broker-controls-open-v1\n"
                );
                fs::write(&config_file, b"{}").unwrap();
                assert!(
                    owner.discover_read_only().is_err(),
                    "a failed discovery attempt cannot authorize a new one"
                );
            }
            if mode == "valid-explicit" {
                assert_eq!(fs::read(&config_file).unwrap(), before);
            }
            assert!(owner.state.as_ref().unwrap().manifest_directory.is_dir());
        }
        let moved = bin.join("saved-docker");
        let earlier = home.join("earlier-bin");
        fs::create_dir(&earlier).unwrap();
        for mode in ["original-route", "earlier-candidate"] {
            let mut input = snapshot();
            input.path = Some(env::join_paths([&earlier, &bin]).unwrap());
            let mut prevalidation = match HostInputs::prepare_active_state_only(
                HostGrant::managed_pi_run(),
                workspace.clone(),
                yaml.clone(),
                input,
                gate(),
                |_| {},
            ) {
                Ok(owner) => owner,
                Err(failure) => panic!("prevalidation preparation: {:?}", failure.error),
            };
            if mode == "original-route" {
                fs::rename(&named_executable, &moved).unwrap();
            } else {
                symlink(&executable, earlier.join("docker")).unwrap();
            }
            assert!(prevalidation.discover_read_only().is_err(), "{mode}");
            if mode == "original-route" {
                fs::rename(&moved, &named_executable).unwrap();
            } else {
                fs::remove_file(earlier.join("docker")).unwrap();
            }
            assert!(
                prevalidation.controls.finish_provision_only().is_err(),
                "an attempted discovery cannot settle as provision-only: {mode}"
            );
            assert!(prevalidation.controls.finish_without_use().is_err());
            assert!(prevalidation.finish_discovery_only().is_err());
            assert!(
                prevalidation.discover_read_only().is_err(),
                "prevalidation refusal consumes the discovery attempt: {mode}"
            );
            let claim = prevalidation.controls.claim().to_owned();
            assert_eq!(
                fs::read(
                    account
                        .join(".pithos-worktree-admission-v1/registry/uses/receipts")
                        .join(claim)
                )
                .unwrap(),
                b"broker-controls-open-v1\n"
            );
        }
        let mut sticky = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            yaml.clone(),
            snapshot(),
            gate(),
            |_| {},
        ) {
            Ok(owner) => owner,
            Err(failure) => panic!("sticky preparation: {:?}", failure.error),
        };
        sticky.discover_read_only().unwrap();
        fs::rename(&named_executable, &moved).unwrap();
        assert!(sticky.finish_discovery_only().is_err());
        fs::rename(&moved, &named_executable).unwrap();
        assert!(
            sticky.finish_discovery_only().is_err(),
            "selection drift observed by the coordinator must remain sticky after restoration"
        );
        assert!(!sticky.controls.discovery_closing());
        drop(sticky);
        let mut state_only = AdmissionTxn::open_active(&control_gate)
            .unwrap()
            .reserve_broker_controls(
                &super::super::state::HostStateLayout::for_home(&home).controls(),
            )
            .unwrap();
        let state =
            HostRunState::provision_active(&home, &workspace, &control_gate, &mut state_only)
                .unwrap();
        let mut mismatched = snapshot();
        mismatched.broker_config = Some(state.config);
        let mismatched_names = mismatched.select_names().unwrap();
        state_only.begin_discovery(&control_gate).unwrap();
        assert!(
            matches!(
                mismatched.discover_read_only_under(
                    &control_gate,
                    &mut state_only,
                    &mismatched_names
                ),
                Err(PreflightError::WorktreeAdmission)
            ),
            "actual discovery must verify the selected paths are covered by this owner"
        );
        assert!(state_only.finish_provision_only().is_err());
        assert!(state_only.finish_discovery_only().is_err());
        assert!(
            mismatched
                .discover_read_only_under(&control_gate, &mut state_only, &mismatched_names)
                .is_err()
        );
        drop(state_only);
        for mode in [
            "projection-publication-sync",
            "projection-marker-sync",
            "prior-materialized-writer",
            "missing-companion",
            "companion-deletion-sync",
            "original-terminal-sync",
            "original-deletion-sync",
            "companion-receipt-sync",
            "original-receipt-sync",
            "released-pair",
        ] {
            let mut paired = match HostInputs::prepare_active_state_only(
                HostGrant::managed_pi_run(),
                workspace.clone(),
                yaml.clone(),
                snapshot(),
                gate(),
                |_| {},
            ) {
                Ok(owner) => owner,
                Err(failure) => panic!("paired preparation: {:?}", failure.error),
            };
            paired.discover_read_only().unwrap();
            let claim = paired.controls.claim().to_owned();
            let marker = account
                .join(".pithos-worktree-admission-v1/registry/uses")
                .join(&claim);
            let original = fs::read(&marker).unwrap();
            if matches!(
                mode,
                "projection-publication-sync"
                    | "projection-marker-sync"
                    | "prior-materialized-writer"
            ) {
                let prior_writer = if mode == "prior-materialized-writer" {
                    let run = paired.state.as_ref().unwrap().run_directory.clone();
                    let other_name = home.join("prior-writer-fixture");
                    fs::rename(&run, &other_name).unwrap();
                    let writer = AdmissionTxn::open_active(&control_gate)
                        .unwrap()
                        .reserve_helper(&[HostBind::same_path(&other_name)], origin.clone())
                        .unwrap()
                        .retain_for_cleanup();
                    fs::rename(&other_name, &run).unwrap();
                    Some(writer)
                } else {
                    if mode == "projection-marker-sync" {
                        crate::worktree_trust::fail_publication_after(1);
                    } else {
                        crate::worktree_trust::fail_next_publication_sync();
                    }
                    None
                };
                assert!(paired.publish_materialized_controls().is_err(), "{mode}");
                if let Some(writer) = prior_writer {
                    let writer_claim = writer.claim().to_owned();
                    drop(writer);
                    AdmissionTxn::open_active(&control_gate)
                        .unwrap()
                        .settle_prepared_claim(&writer_claim)
                        .unwrap();
                }
                assert!(paired.publish_materialized_controls().is_err());
                assert!(paired.finish_discovery_only().is_err());
                assert!(paired.finish_preparation_only().is_err());
                assert_eq!(fs::read(&marker).unwrap(), original);
                continue;
            }
            let companion_claim = paired.publish_materialized_controls().unwrap();
            let companion = marker.parent().unwrap().join(&companion_claim);
            let receipt = companion
                .parent()
                .unwrap()
                .join("receipts")
                .join(&companion_claim);
            if mode == "released-pair" {
                let run = paired.state.as_ref().unwrap().run_directory.clone();
                let original_projection = fs::read(&companion).unwrap();
                drop(paired);
                AdmissionTxn::open_active(&control_gate)
                    .unwrap()
                    .recover_released_prepared()
                    .unwrap();
                for claim in [&claim, &companion_claim] {
                    assert!(
                        AdmissionTxn::open_active(&control_gate)
                            .unwrap()
                            .settle_prepared_claim(claim)
                            .is_err()
                    );
                }
                assert_eq!(fs::read(&marker).unwrap(), original);
                assert_eq!(fs::read(&companion).unwrap(), original_projection);
                let moved_run = home.join("released-generated-run");
                fs::rename(&run, &moved_run).unwrap();
                assert!(
                    AdmissionTxn::open_active(&control_gate)
                        .unwrap()
                        .reserve_helper(&[HostBind::same_path(&moved_run)], origin.clone())
                        .is_err()
                );
                fs::rename(&moved_run, &run).unwrap();
                continue;
            }
            let original_receipt = marker.parent().unwrap().join("receipts").join(&claim);
            match mode {
                "missing-companion" => {
                    fs::remove_file(&receipt).unwrap();
                    assert!(paired.finish_preparation_only().is_err());
                    assert!(marker.exists() && companion.exists());
                    fs::write(&receipt, b"broker-controls-prepared-v1\n").unwrap();
                    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
                }
                "companion-deletion-sync" => {
                    crate::worktree_trust::fail_next_update_sync();
                    assert!(matches!(
                        paired.finish_preparation_only(),
                        Err(
                            crate::worktree_trust::admission::SettlementError::DeletionUncertain(_)
                        )
                    ));
                    assert!(marker.exists() && !companion.exists());
                    assert_eq!(
                        fs::read(&receipt).unwrap(),
                        b"broker-controls-not-used-v1\n"
                    );
                }
                "original-terminal-sync" => {
                    crate::worktree_trust::fail_publication_after(1);
                    assert!(matches!(
                        paired.finish_preparation_only(),
                        Err(crate::worktree_trust::admission::SettlementError::NotConfirmed(_))
                    ));
                    assert!(marker.exists() && !companion.exists() && !receipt.exists());
                    assert_eq!(
                        fs::read(&original_receipt).unwrap(),
                        b"broker-controls-closed-v1\n"
                    );
                }
                "original-deletion-sync" => {
                    crate::worktree_trust::fail_update_after(2);
                    assert!(matches!(
                        paired.finish_preparation_only(),
                        Err(
                            crate::worktree_trust::admission::SettlementError::DeletionUncertain(_)
                        )
                    ));
                    assert!(!marker.exists() && !companion.exists() && !receipt.exists());
                    assert_eq!(
                        fs::read(&original_receipt).unwrap(),
                        b"broker-controls-closed-v1\n"
                    );
                }
                "companion-receipt-sync" | "original-receipt-sync" => {
                    crate::worktree_trust::fail_update_after(if mode == "companion-receipt-sync" {
                        1
                    } else {
                        3
                    });
                    assert_eq!(
                        paired.finish_preparation_only().unwrap(),
                        SettlementOutcome::ReceiptCleanupPending,
                        "{mode}"
                    );
                    assert_eq!(
                        paired.finish_preparation_only().unwrap(),
                        SettlementOutcome::ReceiptCleanupPending
                    );
                    assert!(!marker.exists() && !companion.exists());
                    continue;
                }
                _ => unreachable!(),
            }
            assert_eq!(
                paired.finish_preparation_only().unwrap(),
                SettlementOutcome::Settled,
                "{mode}"
            );
            assert!(!marker.exists() && !companion.exists());
        }
        let before = fs::read_dir(home.join(".pithos-broker/runs"))
            .unwrap()
            .count();
        let mut failed = match HostInputs::prepare_active_state_only(
            HostGrant::managed_pi_run(),
            workspace.clone(),
            yaml,
            snapshot(),
            gate(),
            |_| crate::worktree_trust::fail_next_publication_sync(),
        ) {
            Ok(_) => panic!("uncertain OPEN publication must not provision"),
            Err(failure) => failure,
        };
        assert!(matches!(failed.error, HostError::Directory));
        let mut retained = failed
            .retained
            .take()
            .expect("post-reservation failure must retain the same owner");
        assert!(retained.state.is_none());
        assert_eq!(
            fs::read_dir(home.join(".pithos-broker/runs"))
                .unwrap()
                .count(),
            before
        );
        assert!(retained.controls.finish_without_use().is_err());
        assert!(retained.controls.finish_provision_only().is_err());
        assert!(
            AdmissionTxn::open_active(&retained.gate)
                .unwrap()
                .reserve_helper(&[HostBind::same_path(&actual)], origin)
                .is_err()
        );
        if cfg!(target_os = "macos") {
            // Native Desktop selection is still platform-specific. Exercise
            // its actual generated entry rather than simulating acceptance.
            let plugins = home.join("cli-plugins");
            fs::create_dir(&plugins).unwrap();
            let buildx = plugins.join("docker-buildx");
            fs::write(&buildx, b"#!/bin/sh\nexit 99\n").unwrap();
            fs::set_permissions(&buildx, fs::Permissions::from_mode(0o700)).unwrap();
            let input = || {
                HostInputs::prepare_active_state_only(
                    HostGrant::managed_pi_run(),
                    workspace.clone(),
                    b"toolchains: {}\nsessions: {storage: volume}\n".to_vec(),
                    snapshot(),
                    gate(),
                    |_| {},
                )
            };
            let config_file = home.join(".pithos-broker/config/config.json");
            let mut read_only = match input() {
                Ok(owner) => owner,
                Err(failure) => panic!("Desktop preparation: {:?}", failure.error),
            };
            assert!(read_only.discover_read_only().is_err());
            assert!(!config_file.exists());
            assert!(read_only.controls.finish_provision_only().is_err());
            drop(read_only);
            for existing in [false, true] {
                let prior = fs::metadata(&config_file).ok();
                assert_eq!(prior.is_some(), existing);
                let mut owner = match input() {
                    Ok(owner) => owner,
                    Err(failure) => panic!("Desktop preparation: {:?}", failure.error),
                };
                let found = owner
                    .discover_prepared(true)
                    .expect("actual protected native Desktop generated config discovery");
                assert_eq!(found.config, home.join(".pithos-broker/config"));
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&fs::read(&config_file).unwrap())
                        .unwrap(),
                    serde_json::json!({"cliPluginsExtraDirs":[plugins]})
                );
                let after = fs::metadata(&config_file).unwrap();
                assert_eq!(after.mode() & 0o777, 0o600);
                if let Some(before) = prior {
                    assert_eq!(
                        (
                            before.dev(),
                            before.ino(),
                            before.mtime(),
                            before.mtime_nsec()
                        ),
                        (after.dev(), after.ino(), after.mtime(), after.mtime_nsec())
                    );
                }
                let claim = owner.publish_materialized_controls().unwrap();
                let record: serde_json::Value = serde_json::from_slice(
                    &fs::read(
                        account
                            .join(".pithos-worktree-admission-v1/registry/uses")
                            .join(claim),
                    )
                    .unwrap(),
                )
                .unwrap();
                assert!(record["controls"].as_array().unwrap().iter().any(|control| *control == serde_json::json!({"named":fixture_route(&config_file),"resolved":fixture_route(&config_file)})));
                assert_eq!(
                    owner.finish_preparation_only().unwrap(),
                    SettlementOutcome::Settled
                );
                assert!(config_file.is_file());
            }
        }
        assert!(
            !invocation.exists(),
            "host preparation must never invoke the selected client"
        );
    }

    #[test]
    fn host_preparation_retains_gate_in_actual_prelease_failure_owner() {
        use crate::worktree_trust::transition::TransitionGate;
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        const MODE: &str = "PITHOS_EARLY_GATE_PRELEASE_FIXTURE";
        if std::env::var_os(MODE).is_none() {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().canonicalize().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "broker::host::tests::host_preparation_retains_gate_in_actual_prelease_failure_owner", "--nocapture"])
                .env_clear().env(MODE, "1").env("HOME", home)
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let account = home.join("fixture-account");
        let workspace = home.join("project");
        let bin = home.join("bin");
        for path in [&account, &workspace, &bin] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let executable = bin.join("docker");
        fs::write(&executable, b"#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = home.join("docker.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let prepared = HostInputs::prepare_captured(
            workspace,
            b"toolchains: {}\nsessions: {storage: volume}\n".to_vec(),
            home.clone().into_os_string(),
            HostDockerSnapshot {
                path: Some(bin.into_os_string()),
                docker_host: Some(format!("unix://{}", socket.display()).into()),
                home: Some(home.into_os_string()),
                ..Default::default()
            },
            || TransitionGate::inactive_fixture(&account),
        )
        .unwrap();
        assert!(TransitionGate::transition_fixture(&account).is_err());
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut failure = match prepared.start_offline(HostGrant::managed_pi_run(), endpoint) {
            Ok(_) => panic!("generated Docker client must fail early"),
            Err(failure) => failure,
        };
        assert!(
            matches!(failure.error, HostError::Image(ImageKind::Pi, _)),
            "{:?}",
            failure.error
        );
        assert!(failure.prelease_docker.is_some() && failure.recovery.is_none());
        assert!(TransitionGate::transition_fixture(&account).is_err());
        assert_eq!(failure.poll_cleanup(), RuntimePoll::Complete);
        assert!(TransitionGate::transition_fixture(&account).is_err());
        drop(failure);
        assert!(TransitionGate::transition_fixture(&account).is_ok());
    }

    #[test]
    fn image_error_names_the_image_and_the_failed_build_step() {
        // Arrange
        let error = HostError::Image(
            ImageKind::Pi,
            PreflightError::BuildFailed(BuildStep::PiPatches),
        );

        // Act
        let message = error.to_string();

        // Assert
        assert_eq!(
            message,
            "host Pi image unavailable: docker build failed at the Pi patch step \
             (the pinned Pi may be newer than this pithos supports)"
        );
    }
}
