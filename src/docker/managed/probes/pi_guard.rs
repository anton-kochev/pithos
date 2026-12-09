//! Narrow borrowed selection for the managed guard's fixed Docker operations.
use super::*;
use crate::{
    broker::resources::{GuardParentKind, PiGuardDebt},
    docker::host_guard::{
        GuardSpec,
        active_owner::{ActiveGuard, GuardDocker, GuardRecovery},
    },
    worktree_trust::{
        admission::EngineOrigin,
        guard_run::GuardOwner,
        transition::{PolicyState, TransitionGate},
    },
};
use std::{collections::BTreeSet, ffi::OsString, io};

fn guard_error(_: io::Error) -> ProbeError {
    ProbeError::HostGuard("active managed guard lifecycle not confirmed")
}

enum GuardLifetime {
    Live(Box<ActiveGuard>),
    Recovered(Box<GuardRecovery>),
}
/// Keep the original guard, including prospective debt that could not yet be
/// published. Reopened owners carry cleanup authority only.
pub(in crate::docker::managed) struct ManagedGuardOwner {
    kind: GuardParentKind,
    directory: PathBuf,
    run: String,
    debt: PiGuardDebt,
    published: bool,
    lifetime: GuardLifetime,
}
impl ManagedGuardOwner {
    fn matches_manifest(&self, manifest: &ResourceManifest) -> bool {
        self.directory == manifest.directory() && self.run == manifest.run_id()
    }
    fn matches_debt(&self, manifest: &ResourceManifest, kind: GuardParentKind) -> bool {
        self.matches_manifest(manifest)
            && self.kind == kind
            && self.published
            && manifest
                .guard_for_claim(&self.debt.holder_claim)
                .is_some_and(|(saved_kind, debt)| {
                    saved_kind == kind && !debt.settled && debt.same_identity(&self.debt)
                })
    }
    fn live(&mut self) -> Result<&mut ActiveGuard, ProbeError> {
        match &mut self.lifetime {
            GuardLifetime::Live(guard) => Ok(guard),
            _ => Err(ProbeError::Indeterminate),
        }
    }
}
impl ManagedDocker {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_active_browser_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        request: &str,
        name: &str,
        network: &[String],
        expected_network: Option<&str>,
        ports: BTreeSet<u16>,
        controls: &[PathBuf],
    ) -> Result<(String, String), ProbeError> {
        self.start_active_guard(
            manifest,
            GuardParentKind::Browser,
            request,
            name,
            network,
            expected_network,
            ports,
            controls,
            #[cfg(test)]
            None,
        )
    }
    pub(super) fn start_active_postgres_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        request: &str,
        name: &str,
        network: &[String],
        expected_network: &str,
        controls: &[PathBuf],
    ) -> Result<(String, String), ProbeError> {
        self.start_active_guard(
            manifest,
            GuardParentKind::Postgres,
            request,
            name,
            network,
            Some(expected_network),
            BTreeSet::new(),
            controls,
            #[cfg(test)]
            None,
        )
    }
    #[cfg_attr(test, allow(clippy::too_many_arguments))]
    pub(super) fn start_active_pi_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        request: &str,
        name: &str,
        network: &[String],
        expected_network: Option<&str>,
        ports: BTreeSet<u16>,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(String, String), ProbeError> {
        self.start_active_guard(
            manifest,
            GuardParentKind::Pi,
            request,
            name,
            network,
            expected_network,
            ports,
            &[],
            #[cfg(test)]
            home,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_active_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        kind: GuardParentKind,
        request: &str,
        name: &str,
        network: &[String],
        expected_network: Option<&str>,
        ports: BTreeSet<u16>,
        controls: &[PathBuf],
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(String, String), ProbeError> {
        if self.transition.state() != PolicyState::Active
            || manifest.guard(kind).is_some()
            || kind == GuardParentKind::App && manifest.has_unsettled_app_guard()
        {
            return Err(ProbeError::Admission);
        }
        let pi = if kind == GuardParentKind::App {
            self.confirm_live_pi(manifest, expected_network.ok_or(ProbeError::Admission)?)?
        } else {
            None
        };
        let (postgres, browser) = self.confirm_live_siblings(manifest, kind, expected_network)?;
        let siblings = LiveServiceDebts {
            pi: pi.as_ref(),
            postgres: postgres.as_ref(),
            browser: browser.as_ref(),
        };
        if kind == GuardParentKind::App && !manifest.is_settled_except_app_predecessors(siblings) {
            return Err(ProbeError::Admission);
        }
        let owners = [
            (GuardParentKind::Pi, siblings.pi),
            (GuardParentKind::Postgres, siblings.postgres),
            (GuardParentKind::Browser, siblings.browser),
        ];
        if self.guard_owners.len() != owners.iter().filter(|(_, debt)| debt.is_some()).count()
            || owners.into_iter().any(|(kind, debt)| {
                debt.is_some_and(|debt| {
                    !self
                        .guard_owners
                        .get(&debt.holder_claim)
                        .is_some_and(|owner| owner.matches_debt(manifest, kind))
                })
            })
        {
            return Err(ProbeError::Admission);
        }
        self.check_work()?;
        self.mount_origin()?;
        let selection = self.selection_digest();
        let daemon_id = self.daemon_id.clone().ok_or(PreflightError::Unavailable)?;
        manifest.check_guard_parent_with_siblings(
            kind, request, name, &selection, &daemon_id, siblings,
        )?;
        let image = self
            .guard
            .as_ref()
            .ok_or(ProbeError::HostGuard("the host guard is not configured"))?
            .image
            .clone();
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| ProbeError::Failed)?;
        let spec = GuardSpec {
            name: format!("pithos-guard-{}", hex(&random)),
            image: image.as_str().into(),
            network_options: network.iter().map(Into::into).collect(),
            labels: vec![],
            allowed_ports: ports,
        };
        let shutdown = self.work_shutdown.clone();
        let mut controls = controls.to_vec();
        controls.push(manifest.directory().to_owned());
        let mut budget = CleanupBudget::new();
        #[cfg(test)]
        let expected_origin = EngineOrigin::from_digest(selection.clone(), daemon_id.clone())
            .map_err(|_| ProbeError::Indeterminate)?;
        let (gate, mut docker) = self.guard_adapter_parts(&mut budget)?;
        #[cfg(test)]
        {
            docker.home = home.map(|home| {
                (
                    home,
                    &*manifest,
                    gate,
                    HomeGuardStage::BeforeDebt(&expected_origin),
                )
            });
        }
        let prepared = ActiveGuard::prepare_selected_on(
            gate,
            &mut docker,
            &spec,
            GuardOwner::Managed {
                directory: manifest.directory().to_owned(),
                run: manifest.run_id().into(),
            },
            shutdown,
            &controls,
            expected_network,
        );
        let guard = match prepared {
            Ok(guard) => guard,
            Err(error) => {
                // Preparation independently confirms the selected full network
                // ID. A failed observation must not revive a sibling's proof.
                if pi.is_some() || browser.is_some() || postgres.is_some() {
                    self.invalidate_live_services();
                }
                return Err(guard_error(error));
            }
        };
        let claim = guard.claim().to_owned();
        let debt = PiGuardDebt {
            holder_claim: claim.clone(),
            request: request.into(),
            name: name.into(),
            selection,
            daemon_id,
            settled: false,
        };
        if self.guard_owners.contains_key(&claim) {
            return Err(ProbeError::Indeterminate);
        }
        self.guard_owners.insert(
            claim.clone(),
            ManagedGuardOwner {
                kind,
                directory: manifest.directory().to_owned(),
                run: manifest.run_id().into(),
                debt: debt.clone(),
                published: false,
                lifetime: GuardLifetime::Live(Box::new(guard)),
            },
        );
        // Persist the association before any holder client can execute. If
        // publication fails the prospective owner stays available for cleanup.
        let publication = (|| -> Result<(), ProbeError> {
            #[cfg(test)]
            if let Some(home) = home {
                home.verify_pi_before_guard(manifest, &self.transition, &expected_origin)?;
            }
            manifest.reserve_guard_with_siblings(kind, debt, siblings)?;
            Ok(())
        })();
        if let Err(error) = publication {
            if let Some(owner) = self.guard_owners.get_mut(&claim) {
                if let Ok(guard) = owner.live() {
                    guard.abandon_start();
                }
            }
            return Err(error);
        }
        let mut owner = self
            .guard_owners
            .remove(&claim)
            .ok_or(ProbeError::Indeterminate)?;
        owner.published = true;
        #[cfg(test)]
        let association = owner.debt.clone();
        let result = (|| {
            let guard = owner.live()?;
            let mut budget = CleanupBudget::new();
            let (gate, mut docker) = self.guard_adapter_parts(&mut budget)?;
            #[cfg(not(test))]
            let _ = gate;
            #[cfg(test)]
            {
                docker.home =
                    home.map(|home| (home, &*manifest, gate, HomeGuardStage::Guard(&association)));
            }
            guard.start_holder(&mut docker).map_err(guard_error)?;
            let mut budget = CleanupBudget::new();
            let (gate, mut docker) = self.guard_adapter_parts(&mut budget)?;
            #[cfg(test)]
            {
                docker.home =
                    home.map(|home| (home, &*manifest, gate, HomeGuardStage::Guard(&association)));
            }
            guard.establish(gate, &mut docker).map_err(guard_error)?;
            let id = guard.ready_holder(&mut docker).map_err(guard_error)?;
            Ok((id, claim.clone()))
        })();
        if result.is_err() {
            if let Ok(guard) = owner.live() {
                guard.abandon_start();
            }
            if pi.is_some() || postgres.is_some() || browser.is_some() {
                self.invalidate_live_services();
            }
        }
        self.guard_owners.insert(claim, owner);
        result
    }
    pub(super) fn link_active_pi_guard(
        &mut self,
        manifest: &ResourceManifest,
        #[cfg(test)] binding: Option<(&ManagedHome, &Resource)>,
    ) -> Result<(), ProbeError> {
        let claim = manifest
            .guard(GuardParentKind::Pi)
            .ok_or(ProbeError::Indeterminate)?
            .holder_claim
            .clone();
        self.link_active_guard_claim_associated(
            manifest,
            GuardParentKind::Pi,
            &claim,
            #[cfg(test)]
            binding,
        )
    }
    pub(super) fn link_active_guard(
        &mut self,
        manifest: &ResourceManifest,
        kind: GuardParentKind,
    ) -> Result<(), ProbeError> {
        let claim = manifest
            .guard(kind)
            .ok_or(ProbeError::Indeterminate)?
            .holder_claim
            .clone();
        self.link_active_guard_claim(manifest, kind, &claim)
    }
    pub(super) fn link_active_guard_claim(
        &mut self,
        manifest: &ResourceManifest,
        kind: GuardParentKind,
        claim: &str,
    ) -> Result<(), ProbeError> {
        self.link_active_guard_claim_associated(
            manifest,
            kind,
            claim,
            #[cfg(test)]
            None,
        )
    }
    fn link_active_guard_claim_associated(
        &mut self,
        manifest: &ResourceManifest,
        kind: GuardParentKind,
        claim: &str,
        #[cfg(test)] binding: Option<(&ManagedHome, &Resource)>,
    ) -> Result<(), ProbeError> {
        let mut owner = self
            .guard_owners
            .remove(claim)
            .ok_or(ProbeError::Indeterminate)?;
        let result = (|| {
            if !owner.matches_debt(manifest, kind) || owner.debt.holder_claim != claim {
                return Err(ProbeError::Indeterminate);
            }
            let mut budget = CleanupBudget::new();
            let (gate, mut docker) = self.guard_adapter_parts(&mut budget)?;
            #[cfg(test)]
            {
                docker.home =
                    binding.map(|(home, row)| (home, manifest, gate, HomeGuardStage::Parent(row)));
            }
            let guard = owner.live()?;
            guard.verify_account(gate).map_err(guard_error)?;
            guard
                .link_managed(&mut docker, manifest)
                .map_err(guard_error)?;
            Ok(())
        })();
        if result.is_err() {
            if let Ok(guard) = owner.live() {
                guard.abandon_start();
            }
        }
        self.guard_owners.insert(claim.into(), owner);
        result
    }
    pub(super) fn verify_active_pi_guard(
        &mut self,
        manifest: &ResourceManifest,
        r: &Resource,
    ) -> Result<(), ProbeError> {
        let Some(claim) = r.guard_claim() else {
            return Ok(());
        };
        let mut owner = self
            .guard_owners
            .remove(claim)
            .ok_or(ProbeError::Indeterminate)?;
        let result = (|| {
            if !owner.matches_debt(manifest, owner.kind)
                || owner.debt.holder_claim != claim
                || owner.debt.request != r.request_id
                || owner.debt.name != r.name
            {
                return Err(ProbeError::Indeterminate);
            }
            let mut budget = CleanupBudget::new();
            let (gate, mut docker) = self.guard_adapter_parts(&mut budget)?;
            let guard = owner.live()?;
            guard.verify_account(gate).map_err(guard_error)?;
            guard
                .verify_managed_open(&mut docker, manifest)
                .map_err(guard_error)
        })();
        if result.is_err() {
            if let Ok(guard) = owner.live() {
                guard.abandon_start();
            }
        }
        self.guard_owners.insert(claim.into(), owner);
        result
    }
    /// A held client is intentionally not a finite preflight child. Poll it
    /// separately while the runtime owns the interactive Pi client.
    #[cfg(test)]
    pub(crate) fn fixture_guard_holder_reaped(&self) -> bool {
        self.guard_owners.values().any(|owner| matches!(&owner.lifetime, GuardLifetime::Live(guard) if guard.fixture_holder_reaped()))
    }

    #[cfg(test)]
    pub(crate) fn poll_retained_guard_clients(&mut self) -> bool {
        let mut running = false;
        for owner in self.guard_owners.values_mut() {
            if let GuardLifetime::Live(guard) = &mut owner.lifetime {
                running |= guard.poll_retained_clients().unwrap_or(false);
            }
        }
        running
    }

    pub fn poll_pi_guard_health(&mut self) -> bool {
        let mut healthy = true;
        for owner in self.guard_owners.values_mut() {
            healthy &= owner.live().is_ok_and(ActiveGuard::poll_health);
        }
        if !healthy {
            self.invalidate_live_services();
        }
        healthy
    }
    pub(super) fn settle_active_pi_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        self.settle_active_guard(manifest, budget, GuardParentKind::Pi)
    }
    pub(super) fn settle_active_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        budget: &mut CleanupBudget,
        kind: GuardParentKind,
    ) -> Result<(), ProbeError> {
        if kind == GuardParentKind::App {
            return Err(ProbeError::Admission);
        }
        self.settle_current_guard(manifest, budget, kind, manifest.guard(kind).cloned())
    }
    pub(super) fn settle_active_app_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        self.settle_current_guard(
            manifest,
            budget,
            GuardParentKind::App,
            manifest.unsettled_app_guard().cloned(),
        )
    }
    fn settle_current_guard(
        &mut self,
        manifest: &mut ResourceManifest,
        budget: &mut CleanupBudget,
        kind: GuardParentKind,
        debt: Option<PiGuardDebt>,
    ) -> Result<(), ProbeError> {
        // A positive prospective owner may not have a saved association yet.
        // Do not skip it or select a different lifetime with the same kind.
        let mut retained = self
            .guard_owners
            .iter()
            .filter(|(_, owner)| owner.kind == kind);
        let claim = match (retained.next(), debt.as_ref()) {
            (Some((claim, owner)), saved) => {
                if retained.next().is_some()
                    || !owner.matches_manifest(manifest)
                    || saved.is_some_and(|saved| !saved.same_identity(&owner.debt))
                {
                    return Err(ProbeError::Indeterminate);
                }
                claim.clone()
            }
            (None, Some(debt)) => debt.holder_claim.clone(),
            (None, None) => return Ok(()),
        };
        self.settle_active_guard_claim(manifest, budget, kind, &claim)
    }
    pub(super) fn settle_active_guard_claim(
        &mut self,
        manifest: &mut ResourceManifest,
        budget: &mut CleanupBudget,
        kind: GuardParentKind,
        claim: &str,
    ) -> Result<(), ProbeError> {
        if !self.guard_owners.contains_key(claim) {
            manifest.verify_saved()?;
            let (saved_kind, debt) = manifest
                .guard_for_claim(claim)
                .ok_or(ProbeError::Indeterminate)?;
            if saved_kind != kind {
                return Err(ProbeError::Indeterminate);
            }
            if debt.settled {
                return Ok(());
            }
            let debt = debt.clone();
            let guard = GuardRecovery::reopen(&self.transition, claim).map_err(guard_error)?;
            self.guard_owners.insert(
                claim.into(),
                ManagedGuardOwner {
                    kind,
                    directory: manifest.directory().to_owned(),
                    run: manifest.run_id().into(),
                    debt,
                    published: true,
                    lifetime: GuardLifetime::Recovered(Box::new(guard)),
                },
            );
        }
        let mut owner = self
            .guard_owners
            .remove(claim)
            .ok_or(ProbeError::Indeterminate)?;
        let result = (|| {
            if !owner.matches_manifest(manifest)
                || owner.kind != kind
                || owner.debt.holder_claim != claim
            {
                return Err(ProbeError::Indeterminate);
            }
            manifest.verify_saved()?;
            budget.verify_association(manifest, &self.transition)?;
            // Only a never-dispatched prospective live owner may retry the
            // initial association after a failed publication.
            if manifest.guard_for_claim(claim).is_none() {
                if owner.published {
                    return Err(ProbeError::Indeterminate);
                }
                manifest.reserve_guard(kind, owner.debt.clone(), None)?;
            }
            let (saved_kind, debt) = manifest
                .guard_for_claim(claim)
                .ok_or(ProbeError::Indeterminate)?;
            let debt = debt.clone();
            if saved_kind != kind || !debt.same_identity(&owner.debt) {
                return Err(ProbeError::Indeterminate);
            }
            owner.published = true;
            let (gate, mut docker) = self.guard_adapter_parts(budget)?;
            #[cfg(test)]
            {
                docker.cleanup_manifest = Some((&*manifest, gate));
            }
            #[cfg(not(test))]
            let _ = &mut docker;
            match &mut owner.lifetime {
                GuardLifetime::Live(guard) => {
                    guard
                        .observe_managed_closed(manifest)
                        .map_err(guard_error)?;
                    guard.cleanup(gate, &mut docker).map_err(guard_error)?;
                    if !guard.is_settled() {
                        return Err(ProbeError::Indeterminate);
                    }
                }
                GuardLifetime::Recovered(guard) => {
                    guard
                        .observe_managed_closed(manifest)
                        .map_err(guard_error)?;
                    guard.cleanup(gate, &mut docker).map_err(guard_error)?;
                    if !guard.is_settled() {
                        return Err(ProbeError::Indeterminate);
                    }
                }
            }
            budget.verify_association(manifest, &self.transition)?;
            if !debt.settled {
                manifest.settle_guard(kind, &debt)?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.guard_owners.insert(claim.into(), owner);
        }
        result
    }
}

/// Borrow the existing engine identity and control child; never rediscover a
/// Docker context or reconstruct a fresh owner after an uncertain query.
#[cfg(test)]
#[derive(Clone, Copy)]
enum HomeGuardStage<'a> {
    BeforeDebt(&'a EngineOrigin),
    Guard(&'a PiGuardDebt),
    Parent(&'a Resource),
}

pub(super) struct ManagedGuardDocker<'a, 'home> {
    executable: &'a FrozenPath,
    socket: &'a FrozenPath,
    endpoint: &'a str,
    config: &'a FrozenPath,
    config_file: &'a Option<ConfigFile>,
    changed: &'a mut bool,
    daemon_id: &'a mut Option<String>,
    live_services: [&'a mut Option<DetachedLive>; 2],
    pi_attached: &'a mut Option<PiAttached>,
    supervisor: &'a mut Supervisor,
    limits: Limits,
    budget: &'a mut CleanupBudget<'home>,
    #[cfg(test)]
    home: Option<(
        &'a ManagedHome,
        &'a ResourceManifest,
        &'a TransitionGate,
        HomeGuardStage<'a>,
    )>,
    #[cfg(test)]
    cleanup_manifest: Option<(&'a ResourceManifest, &'a TransitionGate)>,
}
impl ManagedDocker {
    #[cfg(test)]
    pub(super) fn guard_adapter<'a, 'home>(
        &'a mut self,
        budget: &'a mut CleanupBudget<'home>,
    ) -> Result<ManagedGuardDocker<'a, 'home>, ProbeError> {
        self.guard_adapter_parts(budget).map(|(_, adapter)| adapter)
    }
    fn guard_adapter_parts<'a, 'home>(
        &'a mut self,
        budget: &'a mut CleanupBudget<'home>,
    ) -> Result<(&'a TransitionGate, ManagedGuardDocker<'a, 'home>), ProbeError> {
        if self.has_child() {
            return Err(PreflightError::ChildPending.into());
        }
        Ok((
            &self.transition,
            ManagedGuardDocker {
                executable: &self.executable,
                socket: &self.socket,
                endpoint: &self.endpoint,
                config: &self.config,
                config_file: &self.config_file,
                changed: &mut self.changed,
                daemon_id: &mut self.daemon_id,
                live_services: [&mut self.postgres_live, &mut self.browser_live],
                pi_attached: &mut self.pi_attached,
                supervisor: &mut self.control_supervisor,
                limits: self.control_limits,
                budget,
                #[cfg(test)]
                home: None,
                #[cfg(test)]
                cleanup_manifest: None,
            },
        ))
    }
}
impl ManagedGuardDocker<'_, '_> {
    fn invalidate_live_services(&mut self) {
        if let Some(pi) = self.pi_attached.as_mut() {
            pi.invalidated = true;
        }
        for live in self
            .live_services
            .iter_mut()
            .filter_map(|slot| slot.as_mut())
        {
            live.invalidated = true;
        }
    }
    fn check_selection(&mut self) -> io::Result<()> {
        let result = verify_frozen_selection(
            self.executable,
            self.socket,
            self.config,
            self.config_file,
            self.changed,
        )
        .map_err(io::Error::other);
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    fn execute(&mut self, args: &[&str]) -> io::Result<Vec<u8>> {
        if self.supervisor.is_in_flight() {
            return Err(io::Error::other(PreflightError::ChildPending));
        }
        let mut command = self.command(&args.iter().map(OsString::from).collect::<Vec<_>>())?;
        let limits = self.budget.limits(self.limits).map_err(io::Error::other)?;
        *self.supervisor = Supervisor::new(limits, Shutdown::new()).map_err(io::Error::other)?;
        let report = self.supervisor.execute(&mut command);
        self.check_selection()?;
        let report = report.map_err(io::Error::other)?;
        if !matches!(report.outcome,Outcome::Exited(status) if status.success())
            || !report.stdout.is_complete()
            || !report.stderr.is_complete()
            || report.signal_error
            || report.wait_error
            || self.supervisor.is_in_flight()
        {
            return Err(io::Error::other(PreflightError::Unavailable));
        }
        Ok(report.stdout.raw_bytes().to_vec())
    }
}
impl GuardDocker for ManagedGuardDocker<'_, '_> {
    fn origin(&mut self) -> io::Result<EngineOrigin> {
        let result = (|| {
            let bytes = self.execute(&["info", "--format", INFO])?;
            accept_daemon_observation(self.daemon_id, self.changed, &bytes)
                .map_err(io::Error::other)?;
            EngineOrigin::from_digest(
                frozen_selection_digest(
                    self.executable,
                    self.socket,
                    self.config,
                    self.config_file,
                ),
                self.daemon_id
                    .clone()
                    .ok_or_else(|| io::Error::other(PreflightError::Unavailable))?,
            )
        })();
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    fn query(&mut self, args: &[&str]) -> io::Result<Vec<u8>> {
        let before = self.origin()?;
        if args == ["info", "--format", "{{.ID}}"] {
            // PendingUse asks for a raw ID. Translate the *fresh* structured
            // daemon observation, which also checked the managed policy.
            return Ok(format!(
                "{}\n",
                self.daemon_id
                    .as_deref()
                    .ok_or_else(|| io::Error::other(PreflightError::Unavailable))?
            )
            .into_bytes());
        }
        let result = self.execute(args);
        if self.supervisor.is_in_flight() || self.origin()? != before {
            return Err(io::Error::other(PreflightError::Changed));
        }
        result
    }
    fn command(&mut self, args: &[OsString]) -> io::Result<Command> {
        self.check_selection()?;
        let mut command = Command::new(&self.executable.resolved);
        command
            .env_clear()
            .current_dir(&self.config.resolved)
            .arg("--host")
            .arg(self.endpoint)
            .arg("--config")
            .arg(&self.config.resolved)
            .args(args);
        self.check_selection()?;
        Ok(command)
    }
    #[cfg(test)]
    fn verify_associated_startup(&self) -> io::Result<()> {
        if let Some((home, manifest, gate, stage)) = self.home {
            match stage {
                HomeGuardStage::BeforeDebt(origin) => {
                    home.verify_pi_before_guard(manifest, gate, origin)
                }
                HomeGuardStage::Guard(debt) => home.verify_pi_guard_dispatch(manifest, gate, debt),
                HomeGuardStage::Parent(row) => {
                    let origin =
                        EngineOrigin::from_digest(row.selection.clone(), row.daemon_id.clone())?;
                    home.verify_pi_dispatch(manifest, gate, &origin, row)
                }
            }
            .map_err(io::Error::other)?;
        }
        Ok(())
    }
    #[cfg(test)]
    fn verify_associated_cleanup(&self) -> io::Result<()> {
        self.verify_associated_startup()?;
        if let Some((manifest, gate)) = self.cleanup_manifest {
            self.budget
                .verify_association(manifest, gate)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }
    fn removal_limits(&mut self, base: Limits) -> io::Result<Limits> {
        #[cfg(test)]
        super::tests::before_claimed_removal_dispatch(self.budget);
        self.budget.limits(base).map_err(io::Error::other)
    }
    fn control_paths(&self) -> Vec<PathBuf> {
        [
            &self.executable.supplied,
            &self.executable.resolved,
            &self.socket.supplied,
            &self.socket.resolved,
            &self.config.supplied,
            &self.config.resolved,
        ]
        .into_iter()
        .cloned()
        .collect()
    }
}
