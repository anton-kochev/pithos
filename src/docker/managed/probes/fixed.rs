//! Active admission for the existing fixed, synchronous managed probes.
//! The manifest owns local closure; the admission receipt owns the exact
//! created container identity. Neither recovered record authorizes a start.
use super::*;
use crate::worktree_trust::{
    admission::{AdmissionTxn, EngineOrigin, ReservedOrdinary},
    mounts::HostBind,
};

#[derive(Clone, Copy)]
pub(super) enum ClaimedCreateInput<'a> {
    Fixed(#[cfg(test)] Option<&'a ManagedHome>),
    Browser(&'a Path),
    Postgres(&'a postgres::PostgresEnv),
    App,
}

fn fixed_mounts(operation: &ProbeKind) -> Result<(MountPlan, Option<VolumeName>), ProbeError> {
    let mut binds = Vec::new();
    let mut volumes = Vec::new();
    let volume = match operation {
        ProbeKind::Account => None,
        ProbeKind::Credential { source } => {
            binds.push(BindMount {
                bind: HostBind {
                    source: source.into(),
                    destination: "/run/pithos-broker/client.json".into(),
                    writable: false,
                },
                cached: false,
            });
            None
        }
        ProbeKind::Home { volume } | ProbeKind::Provision { volume } => {
            let name = VolumeName::new(volume).map_err(|_| ProbeError::Admission)?;
            let provision = matches!(operation, ProbeKind::Provision { .. });
            volumes.push(VolumeMount {
                name: name.clone(),
                target: "/home/pi".into(),
                writable: provision,
                nocopy: !provision,
            });
            Some(name)
        }
        _ => return Err(ProbeError::Admission),
    };
    let mounts = MountPlan::new(binds, volumes, BTreeMap::new(), vec![])
        .map_err(|_| ProbeError::Admission)?;
    Ok((mounts, volume))
}

impl ManagedDocker {
    pub(super) fn run_claimed_fixed_probe(
        &mut self,
        resources: &mut ResourceManifest,
        mut r: Resource,
        mut args: Vec<String>,
        program: Vec<String>,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        if self.pi_mount_use.is_some()
            || self.app_mount_use.is_some()
            || self.pi_startup_evidence.is_some()
            || self.claimed_probe_flight.is_some()
            || resources
                .resources()
                .iter()
                .any(|r| r.mount_claim().is_some() && !r.mount_settled)
        {
            return Err(PreflightError::ChildPending.into());
        }
        let (mounts, volume) = fixed_mounts(&r.spec.operation)?;
        let origin = self.mount_origin()?;
        let recorded = EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
            .map_err(|_| ProbeError::Indeterminate)?;
        if origin != recorded {
            return Err(PreflightError::Changed.into());
        }
        let mut budget = CleanupBudget::new();
        #[cfg(test)]
        {
            budget.home = home;
        }
        let before = self.fixed_volume(volume.as_ref(), &mut budget)?;
        let binds = mounts.host_binds().cloned().collect::<Vec<_>>();
        let mut controls = vec![
            resources.directory().to_owned(),
            self.executable.supplied.clone(),
            self.executable.resolved.clone(),
            self.socket.supplied.clone(),
            self.socket.resolved.clone(),
            self.config.supplied.clone(),
            self.config.resolved.clone(),
            std::env::current_exe().map_err(|_| ProbeError::Workspace)?,
        ];
        controls
            .extend(crate::web_search::dynamic_control_paths().map_err(|_| ProbeError::Workspace)?);
        controls.extend(binds.iter().map(|b| b.source.clone()));
        let txn = AdmissionTxn::open_active(&self.transition)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        #[cfg(test)]
        if let Some(home) = home {
            home.verify_before_consumer(resources, &self.transition, &origin)?;
        }
        txn.recover_released_prepared()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let reserved = txn
            .reserve_helper_with_controls(&binds, origin.clone(), &controls)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        r.helper_mount_claim = Some(reserved.claim().to_owned());
        args[0] = "create".into();
        args.push("--restart=no".into());
        for arg in mounts.args().map_err(|_| ProbeError::Admission)? {
            args.push(arg.into_string().map_err(|_| ProbeError::Admission)?);
        }
        args.push(r.image.clone());
        args.extend(program);
        self.check_selection()?;
        #[cfg(test)]
        tests::before_intent();
        self.check_work()?;
        #[cfg(test)]
        if let Some(home) = home {
            home.verify_before_consumer(resources, &self.transition, &origin)?;
        }
        resources.begin(r.clone())?;
        let pending = self.create_fixed_probe(
            resources,
            &mut r,
            &args,
            reserved,
            &origin,
            &mounts,
            volume.as_ref(),
            &before,
            &mut budget,
            ClaimedCreateInput::Fixed(
                #[cfg(test)]
                home,
            ),
        )?;
        let id = r.observed_id.clone().ok_or(ProbeError::Indeterminate)?;
        if !pending.matches_created_id(&id)
            || pending.claim() != r.mount_claim().ok_or(ProbeError::Indeterminate)?
        {
            return Err(ProbeError::Indeterminate);
        }
        // The create client closed; the start client has not yet executed.
        // Persist a distinct open barrier before giving it any start authority.
        self.check_work()?;
        pending
            .verify_sources()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        budget.verify_association(resources, &self.transition)?;
        r.local_reaped = false;
        if let Err(error) = resources.update(r.clone()) {
            r.local_reaped = true;
            self.pi_startup_evidence = Some(PiStartupEvidence::new(resources, r, None));
            return Err(error.into());
        }
        let final_check = (|| -> Result<(), ProbeError> {
            if self.mount_origin()? != origin {
                return Err(PreflightError::Changed.into());
            }
            if self.fixed_volume(volume.as_ref(), &mut CleanupBudget::new())? != before {
                return Err(PreflightError::Changed.into());
            }
            pending
                .verify_sources()
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            #[cfg(test)]
            if let Some(home) = home {
                home.verify_fixed_dispatch(resources, &self.transition, &origin, &r)?;
            }
            Ok(())
        })();
        if let Err(error) = final_check {
            r.local_reaped = true;
            self.persist_pi_startup_associated(
                resources,
                r,
                None,
                #[cfg(test)]
                home,
            )?;
            return Err(error);
        }
        let mut command = self.command(&["start".into(), "-a".into(), id]);
        let report = self.execute_claimed_client(&mut command);
        if self.probe_supervisor.is_in_flight() {
            self.claimed_probe_flight = Some(ClaimedProbeFlight::new(resources, &r, None));
            return Err(ProbeError::Indeterminate);
        }
        if !closed_probe_client(&report) {
            return Err(ProbeError::Indeterminate);
        }
        r.local_reaped = true;
        self.persist_pi_startup_associated(
            resources,
            r.clone(),
            None,
            #[cfg(test)]
            home,
        )?;
        // Release the live creation handle before cleanup reopens the exact
        // claim. A reopened handle can settle, never dispatch start.
        drop(pending);
        let rejection = match (&r.spec.operation, &report) {
            (ProbeKind::Home { .. }, Ok(report)) if report.stderr.is_complete() => {
                HomeRejection::parse(report.stderr.raw_bytes())
            }
            _ => None,
        };
        let normal_success = report.is_ok_and(|report| {
            matches!(report.outcome,Outcome::Exited(status) if status.success())
                && report.stdout.is_complete()
                && report.stderr.is_complete()
                && !report.signal_error
                && !report.wait_error
        });
        #[cfg(test)]
        tests::before_fixed_automatic_cleanup(&mut budget);
        // Finite create/start execution has its own deadlines. Reconciliation
        // receives a fresh cleanup allowance and the same retained home owner.
        let mut cleanup = CleanupBudget::new();
        #[cfg(test)]
        {
            cleanup.home = home;
        }
        let exit = self.cleanup_resource(resources, &mut r, &mut cleanup)?;
        cleanup.verify_association(resources, &self.transition)?;
        let success = normal_success && exit == Some(0);
        resources.finish(
            &r.request_id,
            if success {
                State::Succeeded
            } else {
                State::Failed
            },
        )?;
        if success {
            Ok(())
        } else {
            Err(rejection.map_or(ProbeError::Failed, ProbeError::HomeRejected))
        }
    }

    fn fixed_volume(
        &mut self,
        volume: Option<&VolumeName>,
        budget: &mut CleanupBudget,
    ) -> Result<Vec<VolumeObservation>, ProbeError> {
        let Some(name) = volume else {
            return Ok(Vec::new());
        };
        let bytes = self.control_query(
            &[
                "volume",
                "inspect",
                "--format",
                VolumeObservation::FORMAT,
                name.as_str(),
            ],
            budget,
        )?;
        Ok(vec![
            VolumeObservation::parse(&bytes, name).map_err(|_| ProbeError::Indeterminate)?,
        ])
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_fixed_probe(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        args: &[String],
        mut reserved: ReservedOrdinary,
        origin: &EngineOrigin,
        mounts: &MountPlan,
        volume: Option<&VolumeName>,
        before: &[VolumeObservation],
        budget: &mut CleanupBudget,
        input: ClaimedCreateInput<'_>,
    ) -> Result<crate::worktree_trust::admission::PendingUse, ProbeError> {
        if !matches!(
            (&r.spec.operation, input),
            (
                ProbeKind::Account
                    | ProbeKind::Home { .. }
                    | ProbeKind::Provision { .. }
                    | ProbeKind::Credential { .. },
                ClaimedCreateInput::Fixed(..)
            ) | (
                ProbeKind::Browser {
                    guard_claim: Some(_),
                    ..
                },
                ClaimedCreateInput::Browser(_)
            ) | (
                ProbeKind::Postgres {
                    guard_claim: Some(_),
                    ..
                },
                ClaimedCreateInput::Postgres(_)
            ) | (
                ProbeKind::App {
                    guard_claim: Some(_),
                    ..
                },
                ClaimedCreateInput::App
            )
        ) || !reserved.matches_origin(origin)
            || r.mount_claim() != Some(reserved.claim())
            || self.has_child()
        {
            return Err(ProbeError::Admission);
        }
        #[cfg(test)]
        let home = match input {
            ClaimedCreateInput::Fixed(home) => home,
            _ => None,
        };
        #[cfg(test)]
        if let Some(home) = home {
            if let Err(error) = home.verify_fixed_dispatch(resources, &self.transition, origin, r) {
                self.finish_fixed_no_spawn_associated(resources, r, reserved, Some(home))?;
                return Err(error.into());
            }
        }
        if reserved.begin_create().is_err() {
            self.finish_fixed_no_spawn_associated(
                resources,
                r,
                reserved,
                #[cfg(test)]
                home,
            )?;
            return Err(PreflightError::WorktreeAdmission.into());
        }
        let mut command = self.command(args);
        #[cfg(test)]
        tests::before_spawn(&mut command);
        let final_check = (|| -> Result<(), ProbeError> {
            if self.mount_origin()? != *origin || self.fixed_volume(volume, budget)? != before {
                return Err(PreflightError::Changed.into());
            }
            // The reservation excludes another admission transaction here.
            // Poll preceding held guards locally; fresh full sibling proof
            // follows only after complete_creation releases this reservation.
            if matches!(
                input,
                ClaimedCreateInput::Browser(_) | ClaimedCreateInput::App
            ) && !self.poll_pi_guard_health()
            {
                return Err(ProbeError::Admission);
            }
            self.verify_active_pi_guard(resources, r)?;
            match input {
                ClaimedCreateInput::Fixed(..) => {}
                ClaimedCreateInput::Browser(profile) => browser::check_browser_profile(profile)?,
                ClaimedCreateInput::Postgres(env) => {
                    self.confirm_postgres_image(
                        &r.image,
                        match &r.spec.operation {
                            ProbeKind::Postgres { volumes, .. } => volumes,
                            _ => return Err(ProbeError::Admission),
                        },
                        budget,
                    )?;
                    env.verify_file()?;
                }
                ClaimedCreateInput::App => {
                    self.confirm_app_image(&r.image, budget)?;
                }
            }
            reserved
                .verify_sources()
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            #[cfg(test)]
            if let ClaimedCreateInput::Fixed(Some(home)) = input {
                home.verify_fixed_dispatch(resources, &self.transition, origin, r)?;
            }
            Ok(())
        })();
        if let Err(error) = final_check {
            self.finish_fixed_no_spawn_associated(
                resources,
                r,
                reserved,
                #[cfg(test)]
                home,
            )?;
            return Err(error);
        }
        let report = self.execute_claimed_client(&mut command);
        if self.probe_supervisor.is_in_flight() {
            self.claimed_probe_flight = Some(ClaimedProbeFlight::new(
                resources,
                r,
                Some(reserved.retain_for_cleanup()),
            ));
            return Err(ProbeError::Indeterminate);
        }
        if matches!(
            &report,
            Err(crate::lifecycle::Error::Cancelled(_)
                | crate::lifecycle::Error::Spawn(_)
                | crate::lifecycle::Error::InvalidLimits)
        ) {
            self.finish_fixed_no_spawn_associated(
                resources,
                r,
                reserved,
                #[cfg(test)]
                home,
            )?;
            return Err(ProbeError::Failed);
        }
        if !closed_probe_client(&report) {
            return Err(ProbeError::Indeterminate);
        }
        r.local_reaped = true;
        let id = report.as_ref().ok().and_then(confirmed_create_id);
        let Some(id) = id else {
            self.persist_pi_startup_associated(
                resources,
                r.clone(),
                None,
                #[cfg(test)]
                home,
            )?;
            return Err(ProbeError::Indeterminate);
        };
        let mut budget = CleanupBudget::new();
        if self.control_mount_origin(&mut budget).as_ref().ok() != Some(origin) {
            r.local_reaped = false;
            let mut flight =
                ClaimedProbeFlight::new(resources, r, Some(reserved.retain_for_cleanup()));
            flight.completed = report.ok();
            self.claimed_probe_flight = Some(flight);
            return Err(PreflightError::Changed.into());
        }
        r.observed_id = Some(id.clone());
        #[cfg(test)]
        if let Some(home) = home {
            if let Err(error) = home.verify_binding(resources, &self.transition) {
                self.pi_startup_evidence = Some(PiStartupEvidence::new(
                    resources,
                    r.clone(),
                    Some(reserved.retain_for_cleanup()),
                ));
                return Err(error.into());
            }
        }
        if reserved.record_created(&id).is_err() {
            self.pi_startup_evidence = Some(PiStartupEvidence::new(
                resources,
                r.clone(),
                Some(reserved.retain_for_cleanup()),
            ));
            return Err(ProbeError::Indeterminate);
        }
        self.persist_pi_startup_associated(
            resources,
            r.clone(),
            None,
            #[cfg(test)]
            home,
        )?;
        let inspection = match &input {
            ClaimedCreateInput::Browser(_) => self.inspect_browser_resource(r, &id, &mut budget)?.0,
            ClaimedCreateInput::Postgres(env) => {
                let (inspection, _) = self.inspect_postgres_resource(r, &id, &mut budget)?;
                env.verify_container(&inspection)?;
                inspection
            }
            ClaimedCreateInput::App => self.inspect_app_resource(r, &id, &mut budget)?.0,
            ClaimedCreateInput::Fixed(..) => self.inspect_standard_resource(r, &id, &mut budget)?.0,
        };
        if inspection["state"]["Status"] != "created" {
            return Err(ProbeError::Indeterminate);
        }
        let after = self.fixed_volume(volume, &mut budget)?;
        if before != after {
            return Err(PreflightError::Changed.into());
        }
        let (configured, effective) = mounts
            .observe(
                &json!({"HostConfig":inspection["host"],"Mounts":inspection["mounts"]}),
                &after,
            )
            .map_err(|_| ProbeError::Indeterminate)?;
        self.verify_active_pi_guard(resources, r)?;
        #[cfg(test)]
        if let Some(home) = home {
            home.verify_binding(resources, &self.transition)?;
        }
        reserved
            .complete_creation(&configured, &effective)
            .map_err(|_| ProbeError::Indeterminate)
    }

    pub(super) fn finish_fixed_no_spawn(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        reserved: ReservedOrdinary,
    ) -> Result<(), ProbeError> {
        self.finish_fixed_no_spawn_associated(
            resources,
            r,
            reserved,
            #[cfg(test)]
            None,
        )
    }

    fn finish_fixed_no_spawn_associated(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        reserved: ReservedOrdinary,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        r.not_spawned = true;
        r.local_reaped = true;
        r.removed = true;
        self.persist_pi_startup_associated(
            resources,
            r.clone(),
            None,
            #[cfg(test)]
            home,
        )?;
        drop(reserved);
        let mut budget = CleanupBudget::new();
        #[cfg(test)]
        {
            budget.home = home;
        }
        self.settle_pi_mount_claim(resources, r, &mut budget)
    }

    pub(super) fn cleanup_claimed_container(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        budget: &mut CleanupBudget,
    ) -> Result<Option<i64>, ProbeError> {
        if !r.local_reaped || self.has_child() || r.indeterminate {
            return Err(ProbeError::Indeterminate);
        }
        let claim = r.mount_claim().ok_or(ProbeError::Indeterminate)?.to_owned();
        let id = r.observed_id.clone().ok_or(ProbeError::Indeterminate)?;
        let origin = self.control_mount_origin(budget)?;
        let recorded = EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
            .map_err(|_| ProbeError::Indeterminate)?;
        if origin != recorded {
            return Err(PreflightError::Changed.into());
        }
        let mut exit = None;
        if !self.id_absent(&id, budget)? {
            match self.claimed_removal.as_ref() {
                Some(proof) if proof.matches(resources, r) => {}
                None if !r.removal_open => {}
                _ => return Err(ProbeError::Indeterminate),
            }
            if self.mount_use_slot(r).is_none() {
                let pending = AdmissionTxn::open_active(&self.transition)
                    .and_then(|txn| txn.recover_claim(&claim, &origin))
                    .map_err(|_| ProbeError::Indeterminate)?;
                *self.mount_use_slot_mut(r) = Some((r.name.clone(), pending));
            }
            self.verify_claimed_removal(r, &origin, &id)?;
            if r.claimed_detached_service() {
                self.stop_claimed_service(resources, r, &origin, &id, budget)?;
            }
            let observed_exit = self.inspect_closed_claim(r, &id, budget)?;
            budget.verify_association(resources, &self.transition)?;
            if self.claimed_removal.is_none() {
                self.claimed_removal = Some(ClaimedRemoval::new(resources, r));
            }
            r.removal_open = true;
            resources.update(r.clone())?;
            if self.control_mount_origin(budget)? != origin {
                return Err(PreflightError::Changed.into());
            }
            let final_exit = self.inspect_closed_claim(r, &id, budget)?;
            self.verify_claimed_removal(r, &origin, &id)?;
            // Consume live pre-dispatch proof only after the final inspections
            // and receipt check. Once execution is attempted, an error is
            // never a replay instruction. A reopened owner has no such proof.
            #[cfg(test)]
            tests::before_claimed_removal_dispatch(budget);
            let mut command = self.prepare_control_command(&["container", "rm", &id], budget)?;
            budget.verify_association(resources, &self.transition)?;
            self.claimed_removal = None;
            let removal = self.execute_prepared_control(&mut command);
            if self.has_child() || !self.id_absent(&id, budget)? {
                return Err(ProbeError::Indeterminate);
            }
            if removal.is_ok() && observed_exit == final_exit {
                exit = observed_exit;
            }
        }
        budget.verify_association(resources, &self.transition)?;
        if self
            .claimed_removal
            .as_ref()
            .is_some_and(|proof| proof.matches(resources, r))
        {
            self.claimed_removal = None;
        }
        if self
            .claimed_browser_stop
            .as_ref()
            .is_some_and(|proof| proof.matches(resources, r))
        {
            self.claimed_browser_stop = None;
        }
        r.removed = true;
        if matches!(r.spec.operation, ProbeKind::Pi { .. }) {
            r.daemon_exit = exit;
        }
        resources.update(r.clone())?;
        self.release_guard(&r.name);
        self.settle_pi_mount_claim(resources, r, budget)?;
        Ok(exit)
    }

    // Detached start-client closure is not service closure. Stop only this
    // receipt-owned full ID, and never replay an uncertain stop attempt.
    fn stop_claimed_service(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        origin: &EngineOrigin,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        let (inspection, _) = self.inspect_claimed_detached(r, id, budget)?;
        if inspection["state"]["Status"] != "running" {
            if self
                .claimed_browser_stop
                .as_ref()
                .is_some_and(|proof| proof.matches(resources, r))
            {
                self.claimed_browser_stop = None;
            }
            return Ok(());
        }
        if r.removal_open {
            return Err(ProbeError::Indeterminate);
        }
        match self.claimed_browser_stop.as_ref() {
            Some(proof) if proof.matches(resources, r) => {}
            None if !r.browser_stop_open => {
                self.claimed_browser_stop = Some(ClaimedRemoval::new(resources, r));
            }
            _ => return Err(ProbeError::Indeterminate),
        }
        r.browser_stop_open = true;
        resources.update(r.clone())?;
        if self.control_mount_origin(budget)? != *origin {
            return Err(PreflightError::Changed.into());
        }
        let (inspection, _) = self.inspect_claimed_detached(r, id, budget)?;
        if inspection["state"]["Status"] != "running" {
            self.claimed_browser_stop = None;
            return Ok(());
        }
        self.verify_claimed_removal(r, origin, id)?;
        let mut command =
            self.prepare_control_command(&["container", "stop", "--time", "3", id], budget)?;
        self.claimed_browser_stop = None;
        let _ = self.execute_prepared_control(&mut command);
        if self.has_child() {
            return Err(ProbeError::Indeterminate);
        }
        self.inspect_closed_claim(r, id, budget)?;
        Ok(())
    }

    fn verify_claimed_removal(
        &self,
        r: &Resource,
        origin: &EngineOrigin,
        id: &str,
    ) -> Result<(), ProbeError> {
        let (name, pending) = self
            .mount_use_slot(r)
            .as_ref()
            .ok_or(ProbeError::Indeterminate)?;
        if name != &r.name {
            return Err(ProbeError::Indeterminate);
        }
        pending
            .verify_removal_receipt(
                r.mount_claim().ok_or(ProbeError::Indeterminate)?,
                origin,
                id,
            )
            .map_err(|_| ProbeError::Indeterminate)
    }

    fn inspect_claimed_detached(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(Value, Option<i64>), ProbeError> {
        match r.spec.operation {
            ProbeKind::Browser { .. } => self
                .inspect_browser_resource(r, id, budget)
                .map(|(v, exit, _)| (v, exit)),
            ProbeKind::Postgres { .. } => self
                .inspect_postgres_resource(r, id, budget)
                .map(|(v, state)| (v, state.exit_code())),
            ProbeKind::App { .. } => self
                .inspect_app_resource(r, id, budget)
                .map(|(v, state)| (v, state.exit_code)),
            _ => Err(ProbeError::Indeterminate),
        }
    }
    fn inspect_closed_claim(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<Option<i64>, ProbeError> {
        let (inspection, exit) = if r.claimed_detached_service() {
            self.inspect_claimed_detached(r, id, budget)?
        } else {
            self.inspect_standard_resource(r, id, budget)?
        };
        let state = &inspection["state"];
        if !matches!(state["Status"].as_str(), Some("created" | "exited"))
            || state["Running"] != false
            || state["Paused"] != false
            || state["Restarting"] != false
            || state["Dead"] != false
        {
            return Err(ProbeError::Indeterminate);
        }
        Ok(exit)
    }
}
