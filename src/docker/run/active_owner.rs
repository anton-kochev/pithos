//! Dormant plain split-create owner. Production run_inner still requires the
//! inactive policy; prepared holder/home fixtures test the final consumer only.
use super::{
    Bind, RunRequest,
    active_mounts::{ActiveMounts, PlainHomeVolume},
};
use crate::{
    docker::{
        ImmutableImageId, VolumeName,
        home_lease::{ActivePlainHomeUse, HomeMarkerRef},
        host_guard::active_owner::{ActiveGuard, PlainGuardDocker},
        selection::plain::PlainEngine,
    },
    lifecycle::{
        Error as ProcessError, InteractiveChild, InteractiveError, InteractiveLimits,
        InteractivePoll, InteractiveReport, Outcome, Shutdown, Supervisor,
    },
    worktree_trust::{
        admission::{AdmissionTxn, EngineOrigin, PendingUse, ReservedPi},
        plain_run::{PlainPhase, PlainRun, PlainRunSpec},
        transition::TransitionGate,
    },
};
mod recovery;
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(test)]
use std::path::Path;
use std::{collections::BTreeMap, ffi::OsString, io};

#[cfg(test)]
thread_local! {static ASSOC_FAULT:std::cell::Cell<Option<&'static str>>=const{std::cell::Cell::new(None)};}
fn refused() -> io::Error {
    io::Error::other("plain final container creation is not confirmed")
}
fn full_id(id: &str) -> bool {
    crate::broker::resources::full_id(id)
}
fn verify_guard(
    guard: &mut Option<ActiveGuard>,
    run: &PlainRun,
    engine: &mut PlainEngine,
    control: &mut Supervisor,
) -> io::Result<()> {
    if let Some(guard) = guard.as_mut() {
        return guard.verify_plain_open(&mut PlainGuardDocker { engine, control }, run);
    }
    #[cfg(test)]
    if run.spec().guard_claim.is_none() {
        return holder_running(engine, control, &run.spec().holder);
    }
    Err(refused())
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlainImage {
    id: String,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    volumes: Option<BTreeMap<String, Value>>,
}
impl PlainImage {
    fn inspect(
        engine: &mut PlainEngine,
        control: &mut Supervisor,
        reference: &str,
    ) -> io::Result<Self> {
        const FORMAT: &str = r#"{"id":{{json .Id}},"entrypoint":{{json .Config.Entrypoint}},"cmd":{{json .Config.Cmd}},"volumes":{{json .Config.Volumes}}}"#;
        if reference.is_empty() || reference.starts_with('-') {
            return Err(refused());
        }
        let bytes = engine.query(control, ["image", "inspect", "--format", FORMAT, reference])?;
        let image: Self = serde_json::from_slice(&bytes).map_err(|_| refused())?;
        if ImmutableImageId::new(&image.id).is_err()
            || image.entrypoint.is_empty()
            || image.volumes.as_ref().is_some_and(|v| !v.is_empty())
        {
            return Err(refused());
        }
        Ok(image)
    }
    fn resolve(engine: &mut PlainEngine, control: &mut Supervisor, tag: &str) -> io::Result<Self> {
        let first = Self::inspect(engine, control, tag)?;
        if Self::inspect(engine, control, &first.id)? != first {
            return Err(refused());
        }
        Ok(first)
    }
}

fn inspect_exact(
    engine: &mut PlainEngine,
    control: &mut Supervisor,
    id: &str,
) -> io::Result<Value> {
    if !full_id(id) {
        return Err(refused());
    }
    let bytes = engine.query(
        control,
        ["container", "inspect", "--format", "{{json .}}", id],
    )?;
    let inspected: Value = serde_json::from_slice(&bytes).map_err(|_| refused())?;
    if inspected["Id"] != id {
        return Err(refused());
    }
    Ok(inspected)
}
fn holder_running(engine: &mut PlainEngine, control: &mut Supervisor, id: &str) -> io::Result<()> {
    let value = inspect_exact(engine, control, id)?;
    let state = &value["State"];
    if state["Status"] != "running"
        || state["Running"] != true
        || ["Paused", "Restarting", "Dead"]
            .iter()
            .any(|key| state[*key] != false)
    {
        return Err(refused());
    }
    Ok(())
}

/// Shared removal rule for a live or recovered owner with positive local
/// closure and an associated exact receipt. Reopening RemovalOpen sets the
/// attempt flag; the durable barrier alone never authorizes a replay.
fn remove_exact_closed(
    run: &mut PlainRun,
    attempted: &mut bool,
    pending: Option<&PendingUse>,
    engine: &mut PlainEngine,
    control: &mut Supervisor,
    origin: &EngineOrigin,
) -> io::Result<()> {
    if control.is_in_flight() || origin != &run.spec().origin || engine.origin(control)? != *origin
    {
        return Err(refused());
    }
    let id = match run.phase() {
        PlainPhase::CreatedClosed(id)
        | PlainPhase::Closed(id)
        | PlainPhase::RemovalOpen(id)
        | PlainPhase::Removed(id) => id.clone(),
        _ => return Err(refused()),
    };
    if !engine.id_absent(control, &id)? {
        if *attempted || matches!(run.phase(), PlainPhase::Removed(_)) {
            return Err(refused());
        }
        let value = inspect_exact(engine, control, &id)?;
        let state = &value["State"];
        if value["Image"] != run.spec().image
            || value["Config"]["Labels"]["dev.pithos.mount-claim"] != run.spec().claim
            || !matches!(state["Status"].as_str(), Some("created" | "exited"))
            || ["Running", "Paused", "Restarting", "Dead"]
                .iter()
                .any(|key| state[*key] != false)
        {
            return Err(refused());
        }
        pending
            .ok_or_else(refused)?
            .verify_removal_receipt(&run.spec().claim, origin, &id)?;
        let mut command = engine.command(["rm", id.as_str()])?;
        run.advance(PlainPhase::RemovalOpen(id.clone()))?;
        if engine.origin(control)? != *origin {
            return Err(refused());
        }
        *attempted = true;
        let result = control.execute(&mut command);
        if matches!(
            result,
            Err(ProcessError::Cancelled(_) | ProcessError::Spawn(_) | ProcessError::InvalidLimits)
        ) && !control.is_in_flight()
        {
            *attempted = false;
        }
        // Non-forced rm cannot establish absence by its exit status.
        if control.is_in_flight()
            || engine.origin(control)? != *origin
            || !engine.id_absent(control, &id)?
        {
            return Err(refused());
        }
    }
    run.advance(PlainPhase::Removed(id))
}

// The outer fixture retains the selected engine and both supervisors. This
// owner keeps its transition gate, exact claim, home marker and any positive
// one-shot evidence even when an operation or its publication fails.
struct PlainCreate {
    _gate: TransitionGate,
    guard: Option<ActiveGuard>,
    plan: ActiveMounts,
    image: PlainImage,
    home_before: PlainHomeVolume,
    volume: VolumeName,
    run: PlainRun,
    home_use: Option<ActivePlainHomeUse>,
    home_reference: Option<HomeMarkerRef>,
    reserved: Option<ReservedPi>,
    pending: Option<PendingUse>,
    args: Vec<OsString>,
    command: Vec<String>,
    explicit_env: BTreeMap<String, String>,
    child_env: BTreeMap<String, String>,
    attempted: bool,
    confirmed_id: Option<String>,
    no_spawn: bool,
    attach_attempted: bool,
    attach_no_spawn: bool,
    attached: Option<InteractiveChild>,
    attach_report: Option<InteractiveReport>,
    removal_attempted: bool,
    #[cfg(test)]
    publication_fault: Option<&'static str>,
}
impl PlainCreate {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        gate: TransitionGate,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
        request: RunRequest<'_>,
        pi_args: Option<&[String]>,
        optional: &[Bind],
        holder: &str,
        pid: u32,
    ) -> io::Result<Self> {
        Self::prepare_inner(
            &mut Some(gate),
            engine,
            control,
            request,
            pi_args,
            optional,
            holder,
            None,
            pid,
        )
    }
    /// The caller retains the guard until the final consumer's own durable
    /// record exists. Any association failure returns cleanup-only ownership.
    #[allow(clippy::too_many_arguments)]
    fn prepare_guarded(
        gate: &mut Option<TransitionGate>,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
        request: RunRequest<'_>,
        pi_args: Option<&[String]>,
        optional: &[Bind],
        guard: &mut Option<ActiveGuard>,
        pid: u32,
    ) -> io::Result<Self> {
        let live = guard.as_mut().ok_or_else(refused)?;
        live.verify_account(gate.as_ref().ok_or_else(refused)?)?;
        let holder = live.ready_holder(&mut PlainGuardDocker { engine, control })?;
        let claim = live.claim().to_owned();
        let mut owner = match Self::prepare_inner(
            gate,
            engine,
            control,
            request,
            pi_args,
            optional,
            &holder,
            Some(claim),
            pid,
        ) {
            Ok(owner) => owner,
            Err(error) => {
                live.abandon_start();
                return Err(error);
            }
        };
        owner.guard = guard.take();
        if !owner.attempted
            && owner
                .guard
                .as_mut()
                .ok_or_else(refused)?
                .link_plain(&mut PlainGuardDocker { engine, control }, &owner.run)
                .is_err()
        {
            if let Some(reserved) = owner.reserved.take() {
                owner.pending = Some(reserved.retain_for_cleanup());
            }
            owner.attempted = true;
            owner.no_spawn = true;
        }
        Ok(owner)
    }
    #[allow(clippy::too_many_arguments)]
    fn prepare_inner(
        gate_slot: &mut Option<TransitionGate>,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
        request: RunRequest<'_>,
        pi_args: Option<&[String]>,
        optional: &[Bind],
        holder: &str,
        guard_claim: Option<String>,
        pid: u32,
    ) -> io::Result<Self> {
        let gate = gate_slot.as_ref().ok_or_else(refused)?;
        // The first final-consumer fixture has no live browser/helper owner.
        // Do not silently omit any of its late arguments or mount sources.
        if request.environment.browser.is_some() {
            return Err(refused());
        }
        let origin = engine.origin(control)?;
        let image = PlainImage::resolve(engine, control, request.image_tag)?;
        let volume = VolumeName::new(&format!("pithos-home-{}", request.project))
            .map_err(io::Error::other)?;
        let home_before = PlainHomeVolume::inspect(engine, control, &volume)?;
        #[cfg(test)]
        if guard_claim.is_none() {
            holder_running(engine, control, holder)?;
        }
        if engine.origin(control)? != origin {
            return Err(refused());
        }
        let home_root = gate.active_home_root()?;
        // The entire account admission root, including the not-yet-created
        // home lease directory, is already excluded from every bind.
        let controls = engine.control_paths();
        let (plan, reserved) = ActiveMounts::reserve_for_launch(
            gate,
            request.workspace,
            pi_args,
            optional,
            &[],
            None,
            volume.clone(),
            origin.clone(),
            &controls,
        )?;
        let layout = plan.layout()?;
        let mut explicit_env: BTreeMap<_, _> =
            crate::docker::workspace::git_safe_directory(layout.workdir)
                .into_iter()
                .chain(["COLORTERM=truecolor".into()])
                .chain(layout.linked_environment())
                .map(|s| {
                    let (key, value) = s.split_once('=').expect("fixed environment entry");
                    (key.to_owned(), value.to_owned())
                })
                .collect();
        let mut child_env = BTreeMap::new();
        if let Some(url) = request.environment.clipboard_url {
            child_env.insert("PITHOS_CLIPBOARD_URL".into(), url.to_owned());
            explicit_env.extend(child_env.clone());
        }
        let mut args = plan.create_args(
            &ImmutableImageId::new(&image.id).map_err(io::Error::other)?,
            request.project,
            pid,
            reserved.claim(),
            request.environment,
            request.command,
            Some(holder),
        )?;
        if let Some(root) = request.session_root {
            if !root.starts_with(request.workspace) {
                return Err(refused());
            }
            super::insert_session_dir(&mut args, root, layout.workdir);
            let value = crate::sessions::directory_for_cwd(root, layout.workdir);
            explicit_env.insert(
                "PI_CODING_AGENT_SESSION_DIR".into(),
                value.to_str().ok_or_else(refused)?.to_owned(),
            );
        }
        let command = if request.command.is_empty() {
            image.cmd.clone()
        } else {
            request.command.to_vec()
        };
        let spec = PlainRunSpec {
            claim: reserved.claim().to_owned(),
            origin,
            image: image.id.clone(),
            home: volume.as_str().into(),
            holder: holder.into(),
            guard_claim,
            name: format!("pithos-{}-{pid}", request.project),
            home_root,
        };
        let mut run = PlainRun::prepare(gate, spec)?;
        let home_use =
            ActivePlainHomeUse::acquire_in_account(gate, &volume, reserved.claim(), false)?;
        // Once a protected marker is durable, retain its live handle even
        // when capturing/publishing the reference fails. The returned owner
        // then has no create authority, only positive no-exec recovery.
        let home_reference = home_use.reference(&volume, reserved.claim()).ok();
        let associated = (|| -> io::Result<()> {
            let reference = home_reference.clone().ok_or_else(refused)?;
            #[cfg(test)]
            match ASSOC_FAULT.with(|fault| fault.take()) {
                Some("before") => {
                    return Err(io::Error::other(
                        "fixture association failed before replacement",
                    ));
                }
                Some("sync") => crate::worktree_trust::fail_next_publication_sync(),
                _ => {}
            }
            run.associate_home(reference)
        })()
        .is_ok();
        let (reserved, pending) = if associated {
            (Some(reserved), None)
        } else {
            (None, Some(reserved.retain_for_cleanup()))
        };
        Ok(Self {
            _gate: gate_slot.take().ok_or_else(refused)?,
            guard: None,
            plan,
            image,
            home_before,
            volume,
            run,
            home_use: Some(home_use),
            home_reference,
            reserved,
            pending,
            args,
            command,
            explicit_env,
            child_env,
            attempted: !associated,
            confirmed_id: None,
            no_spawn: !associated,
            attach_attempted: false,
            attach_no_spawn: false,
            attached: None,
            attach_report: None,
            removal_attempted: false,
            #[cfg(test)]
            publication_fault: None,
        })
    }
    fn create_once(
        &mut self,
        engine: &mut PlainEngine,
        work: &mut Supervisor,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        if self.attempted {
            return Err(refused());
        }
        self.attempted = true;
        self.no_spawn = true;
        let result = self.create_inner(engine, work, control);
        if result.is_err() {
            if let Some(reserved) = self.reserved.take() {
                self.pending = Some(reserved.retain_for_cleanup());
            }
            if self.no_spawn {
                // Even if this write fails, the live owner retains positive
                // no-exec evidence for a later recovery-only publication.
                self.run.advance(PlainPhase::NotSpawned)?;
            }
        }
        result
    }
    fn create_inner(
        &mut self,
        engine: &mut PlainEngine,
        work: &mut Supervisor,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        let origin = engine.origin(control)?;
        let reserved = self.reserved.as_mut().ok_or_else(refused)?;
        if work.is_in_flight()
            || origin != self.run.spec().origin
            || !reserved.matches_origin(&origin)
        {
            return Err(refused());
        }
        if PlainHomeVolume::inspect(engine, control, &self.volume)? != self.home_before {
            return Err(refused());
        }
        verify_guard(&mut self.guard, &self.run, engine, control)?;
        self.run.advance(PlainPhase::CreateOpen)?;
        reserved.begin_create()?;
        let mut command = engine.command(&self.args)?;
        command.envs(&self.child_env);
        if engine.origin(control)? != origin {
            return Err(refused());
        }
        verify_guard(&mut self.guard, &self.run, engine, control)?;
        reserved.verify_sources()?;
        self.no_spawn = false;
        let report = work.execute(&mut command);
        if matches!(
            report,
            Err(ProcessError::Cancelled(_) | ProcessError::Spawn(_) | ProcessError::InvalidLimits)
        ) && !work.is_in_flight()
        {
            self.no_spawn = true;
        }
        if work.is_in_flight() || engine.origin(control)? != origin {
            return Err(refused());
        }
        let report = report.map_err(|_| refused())?;
        if !matches!(report.outcome,Outcome::Exited(status) if status.success())
            || report.signal_error
            || report.wait_error
            || !report.stdout.is_complete()
            || !report.stderr.is_complete()
        {
            return Err(refused());
        }
        let id = std::str::from_utf8(report.stdout.raw_bytes())
            .ok()
            .and_then(|s| s.strip_suffix('\n'))
            .filter(|s| full_id(s))
            .ok_or_else(refused)?
            .to_owned();
        self.confirmed_id = Some(id.clone());
        #[cfg(test)]
        if self.publication_fault == Some("receipt") {
            crate::worktree_trust::fail_next_publication_sync();
        }
        reserved.record_created(&id)?;
        #[cfg(test)]
        match self.publication_fault {
            Some("record") => crate::worktree_trust::fail_next_publication_sync(),
            Some("record-before") => crate::worktree_trust::fail_next_replacement(),
            _ => {}
        }
        self.run.advance(PlainPhase::CreatedClosed(id.clone()))?;
        // A warning can accompany a successful Docker create. It may stop
        // this fixture's launch policy, but cannot erase the known container.
        if !report.stderr.raw_bytes().is_empty() {
            return Err(refused());
        }
        let value = inspect_exact(engine, control, &id)?;
        if PlainHomeVolume::inspect(engine, control, &self.volume)? != self.home_before {
            return Err(refused());
        }
        verify_guard(&mut self.guard, &self.run, engine, control)?;
        let (configured, effective) = self.inspect_created(&id, &value)?;
        let reserved = self.reserved.take().ok_or_else(refused)?;
        self.pending = Some(reserved.complete_creation(&configured, &effective)?);
        Ok(())
    }
    /// Cleanup-only retry. Never issue another create request or restore
    /// launch authority after a failed creation/publication/inspection.
    fn retry_startup_evidence(&mut self) -> io::Result<()> {
        if !self.attempted || self.verified() {
            return Err(refused());
        }
        if self.no_spawn {
            self.run.retry_uncertain()?;
            if self.run.home_marker().is_none() {
                if self.home_reference.is_none() {
                    self.home_reference = Some(
                        self.home_use
                            .as_ref()
                            .ok_or_else(refused)?
                            .reference(&self.volume, self.run.spec().claim.as_str())?,
                    );
                }
                self.run
                    .associate_home(self.home_reference.clone().ok_or_else(refused)?)?;
            }
            return self.run.advance(PlainPhase::NotSpawned);
        }
        let id = self.confirmed_id.as_ref().ok_or_else(refused)?;
        if self.run.phase() != &PlainPhase::CreatedClosed(id.clone()) {
            self.pending
                .as_mut()
                .ok_or_else(refused)?
                .record_created(id)?;
        }
        self.run.retry_uncertain()?;
        self.run.advance(PlainPhase::CreatedClosed(id.clone()))
    }
    fn start_attach(
        &mut self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
        shutdown: Shutdown,
    ) -> io::Result<()> {
        if self.attach_attempted || !self.verified() {
            return Err(refused());
        }
        self.attach_attempted = true;
        self.attach_no_spawn = true;
        let result = self.start_attach_inner(engine, control, shutdown);
        if result.is_err() && self.attach_no_spawn {
            self.publish_attach_closure()?;
        }
        result
    }
    fn start_attach_inner(
        &mut self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
        shutdown: Shutdown,
    ) -> io::Result<()> {
        let id = self.confirmed_id.clone().ok_or_else(refused)?;
        if self.run.phase() != &PlainPhase::CreatedClosed(id.clone())
            || engine.origin(control)? != self.run.spec().origin
        {
            return Err(refused());
        }
        self.pending
            .as_ref()
            .ok_or_else(refused)?
            .verify_sources()?;
        if PlainHomeVolume::inspect(engine, control, &self.volume)? != self.home_before {
            return Err(refused());
        }
        verify_guard(&mut self.guard, &self.run, engine, control)?;
        let value = inspect_exact(engine, control, &id)?;
        self.inspect_created(&id, &value)?;
        let mut child = InteractiveChild::new(InteractiveLimits::default(), shutdown)
            .map_err(io::Error::other)?;
        let mut command = engine.command(["start", "-ai", id.as_str()])?;
        #[cfg(test)]
        if self.publication_fault == Some("attach") {
            crate::worktree_trust::fail_next_publication_sync();
            crate::worktree_trust::fail_next_update_sync();
        }
        self.run.advance(PlainPhase::AttachOpen(id))?;
        if engine.origin(control)? != self.run.spec().origin {
            return Err(refused());
        }
        self.pending
            .as_ref()
            .ok_or_else(refused)?
            .verify_sources()?;
        verify_guard(&mut self.guard, &self.run, engine, control)?;
        self.attach_no_spawn = false;
        match child.start(&mut command) {
            Ok(()) => {
                self.attached = Some(child);
                Ok(())
            }
            Err(error) => {
                self.attach_no_spawn =
                    !matches!(error, InteractiveError::Busy) && !child.is_in_flight();
                self.attached = Some(child);
                Err(io::Error::other(error))
            }
        }
    }
    // Retain the actual child and terminal owner. A failed poll or state
    // publication cannot substitute for positive local reaping/restoration.
    fn poll_attach(&mut self) -> io::Result<Option<&InteractiveReport>> {
        if self.attach_report.is_none() {
            let child = self.attached.as_mut().ok_or_else(refused)?;
            if self
                .guard
                .as_mut()
                .is_some_and(|guard| !guard.poll_health())
            {
                child.request_shutdown(crate::lifecycle::ShutdownReason::Requested);
            }
            match child.poll() {
                InteractivePoll::Finished(report) => self.attach_report = Some(report),
                InteractivePoll::Running => return Ok(None),
                _ => return Err(refused()),
            }
        }
        self.publish_attach_closure()?;
        Ok(self.attach_report.as_ref())
    }
    fn publish_attach_closure(&mut self) -> io::Result<()> {
        if !self.attach_attempted
            || self
                .attached
                .as_ref()
                .is_some_and(InteractiveChild::is_in_flight)
            // attach_report is assigned only from InteractivePoll::Finished:
            // reaping and restoration are confirmed even if a prior wait failed.
            || !(self.attach_no_spawn || self.attach_report.is_some())
        {
            return Err(refused());
        }
        self.run.retry_uncertain()?;
        let id = self.confirmed_id.clone().ok_or_else(refused)?;
        match self.run.phase() {
            PlainPhase::CreatedClosed(_) if self.attach_no_spawn => Ok(()),
            PlainPhase::AttachOpen(_) | PlainPhase::Closed(_) => {
                self.run.advance(PlainPhase::Closed(id))
            }
            _ => Err(refused()),
        }
    }
    /// Only the final consumer; associated home/helper lifetimes are separate.
    /// Detach can close the local CLI while the container is still running.
    fn remove_closed(
        &mut self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        let id = self.confirmed_id.clone().ok_or_else(refused)?;
        if self
            .attached
            .as_ref()
            .is_some_and(InteractiveChild::is_in_flight)
            || control.is_in_flight()
        {
            return Err(refused());
        }
        self.run.retry_uncertain()?;
        // Reconcile a previously uncertain attach barrier before inspecting
        // or removing anything. A cached closed phase is not durable proof.
        if matches!(self.run.phase(), PlainPhase::AttachOpen(_)) {
            self.publish_attach_closure()?;
        }
        if !matches!(self.run.phase(),PlainPhase::CreatedClosed(saved)|PlainPhase::Closed(saved)|PlainPhase::RemovalOpen(saved)|PlainPhase::Removed(saved) if saved==&id)
        {
            return Err(refused());
        }
        self.attach_attempted = true;
        let origin = engine.origin(control)?;
        if origin != self.run.spec().origin {
            return Err(refused());
        }
        if !self.run.mounts_settled() && self.pending.is_none() {
            // complete_creation consumes its reservation on failure. Recover
            // only the exact closed claim; this handle cannot authorize start.
            let pending =
                AdmissionTxn::open_active(&self._gate)?.recover_claim(self.claim(), &origin)?;
            if pending.recovered_id() != Some(id.as_str()) {
                return Err(refused());
            }
            self.pending = Some(pending);
        }
        remove_exact_closed(
            &mut self.run,
            &mut self.removal_attempted,
            self.pending.as_ref(),
            engine,
            control,
            &origin,
        )?;
        if !self.run.mounts_settled() {
            self.pending
                .as_mut()
                .ok_or_else(refused)?
                .settle_closed(&origin, |args| engine.query(control, args))
                .map_err(io::Error::other)?;
            self.run.mark_mount_settled()?;
        }
        Ok(())
    }
    fn settle_no_spawn(&mut self) -> io::Result<()> {
        if !self.no_spawn || self.confirmed_id.is_some() {
            return Err(refused());
        }
        self.retry_startup_evidence()?;
        if !self.run.mounts_settled() {
            // The separate run record now supplies durable positive no-exec
            // evidence; release the intent owner before exact settlement.
            self.pending.take();
            AdmissionTxn::open_active(&self._gate)?
                .settle_no_spawn_claim_for(self.claim(), &self.run.spec().origin)
                .map_err(io::Error::other)?;
            self.run.mark_mount_settled()?;
        }
        Ok(())
    }
    /// Caller must positively settle every associated helper that uses home
    /// before calling. Final container removal alone does not establish this.
    fn finish_guard_after_consumer(
        &mut self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        self.run.retry_uncertain()?;
        if !self.run.mounts_settled() {
            return Err(refused());
        }
        if let Some(guard) = self.guard.as_mut() {
            guard.observe_plain_closed(&self.run)?;
            guard.cleanup(&self._gate, &mut PlainGuardDocker { engine, control })?;
        } else if self.run.spec().guard_claim.is_some() {
            return Err(refused());
        }
        Ok(())
    }
    fn finish_home_after_helpers_closed(&mut self) -> io::Result<()> {
        if self.run.spec().guard_claim.is_some()
            && !self.guard.as_ref().is_some_and(ActiveGuard::is_settled)
        {
            return Err(refused());
        }
        self.run.retry_uncertain()?;
        if !self.run.mounts_settled() {
            return Err(refused());
        }
        if self.run.home_settled() {
            return Ok(());
        }
        if let Some(home) = self.home_use.take() {
            home.finish()?;
        } else {
            ActivePlainHomeUse::recover_closed(self.run.home_marker().ok_or_else(refused)?)?;
        }
        self.run.mark_home_settled()
    }
    fn inspect_created(
        &self,
        id: &str,
        value: &Value,
    ) -> io::Result<(
        Vec<crate::worktree_trust::mounts::HostBind>,
        Vec<crate::worktree_trust::mounts::HostBind>,
    )> {
        let spec = self.run.spec();
        let config = &value["Config"];
        let host = &value["HostConfig"];
        let state = &value["State"];
        let empty_array = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
        let empty_map = |v: &Value| v.is_null() || v.as_object().is_some_and(|m| m.is_empty());
        if value["Id"] != id
            || value["Name"] != format!("/{}", spec.name)
            || value["Image"] != spec.image
            || config["Image"] != spec.image
            || config["User"] != "501:20"
            || config["WorkingDir"] != self.plan.layout()?.workdir
            || config["Entrypoint"] != json!(self.image.entrypoint)
            || config["Cmd"] != json!(self.command)
            || config["Labels"]["dev.pithos.mount-claim"] != spec.claim
            || !config.get("Volumes").is_some_and(empty_map)
            || [
                "Tty",
                "OpenStdin",
                "AttachStdin",
                "AttachStdout",
                "AttachStderr",
                "StdinOnce",
            ]
            .iter()
            .any(|key| config[*key] != true)
            || host["AutoRemove"] != false
            || host["Privileged"] != false
            || host["ReadonlyRootfs"] != false
            || host["NetworkMode"] != format!("container:{}", spec.holder)
            || host["RestartPolicy"] != json!({"Name":"no","MaximumRetryCount":0})
            || host["PidMode"] != ""
            || host["UsernsMode"] != ""
            || host["IpcMode"] != "private"
            || ["ExtraHosts", "CapAdd", "Devices", "DeviceRequests"]
                .iter()
                .any(|key| !empty_array(&host[*key]))
            || !empty_map(&host["PortBindings"])
            || state["Status"] != "created"
            || state["Error"] != ""
            || ["Running", "Paused", "Restarting", "Dead"]
                .iter()
                .any(|key| state[*key] != false)
        {
            return Err(refused());
        }
        let env = config["Env"].as_array().ok_or_else(refused)?;
        if env
            .iter()
            .any(|entry| entry.as_str().is_none_or(|s| !s.contains('=')))
        {
            return Err(refused());
        }
        for (key, expected) in &self.explicit_env {
            let mut values = env
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|s| s.split_once('='))
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v);
            if values.next() != Some(expected.as_str()) || values.next().is_some() {
                return Err(refused());
            }
        }
        if !self.explicit_env.contains_key("PITHOS_LINKED_GIT_LAYOUT")
            && env
                .iter()
                .filter_map(Value::as_str)
                .any(|s| s.starts_with("PITHOS_LINKED_GIT_LAYOUT="))
        {
            return Err(refused());
        }
        self.plan.observe(value, &self.home_before)
    }
    fn claim(&self) -> &str {
        &self.run.spec().claim
    }
    fn phase(&self) -> &PlainPhase {
        self.run.phase()
    }
    fn verified(&self) -> bool {
        self.confirmed_id.as_ref().is_some_and(|id| {
            self.pending
                .as_ref()
                .is_some_and(|p| p.matches_created_id(id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        docker::selection::plain::{PlainSelection, PlainSnapshot},
        lifecycle::{Limits, Shutdown},
    };
    use serde_json::json;
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixListener},
        path::PathBuf,
    };
    const ID: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const HOLDER: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const IMAGE: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const VOLUME: &str = "pithos-home-demo";
    const MOUNTPOINT: &str = "/var/lib/docker/volumes/pithos-home-demo/_data";
    fn supervisor() -> Supervisor {
        Supervisor::new(Limits::default(), Shutdown::new()).unwrap()
    }
    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        workspace: PathBuf,
        _socket: UnixListener,
        gate: Option<TransitionGate>,
        engine: PlainEngine,
        work: Supervisor,
        control: Supervisor,
    }
    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            let account = root.join("account");
            fs::create_dir(&account).unwrap();
            let gate = TransitionGate::active_fixture(&account).unwrap();
            for dir in ["bin", "prefs"] {
                fs::create_dir(root.join(dir)).unwrap();
            }
            let endpoint = root.join("docker.sock");
            let socket = UnixListener::bind(&endpoint).unwrap();
            let context = json!({"name":"fixture","host":format!("unix://{}",endpoint.display()),"skip_tls_verify":false,"tls":{}});
            let image = json!({"id":IMAGE,"entrypoint":["/usr/bin/tini","--","/usr/local/bin/entrypoint.sh"],"cmd":["pi-launch"],"volumes":null});
            let volume = json!({"name":VOLUME,"driver":"local","scope":"local","options":null,"mountpoint":MOUNTPOINT,"created_at":"2026-12-08T00:00:00Z"});
            let holder = json!({"Id":HOLDER,"State":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"Dead":false}});
            let script = format!(
                r#"#!/bin/sh
set -eu
[ "$1" = --config ]
if [ "$3" = context ]; then printf '%s\n' '{context}'; exit 0; fi
[ "$3" = --host ]; shift 4
case "$1" in
info) [ ! -f deny-info ]; daemon=fixture-daemon; if [ -f other-daemon ]; then daemon=other-daemon; fi
 if [ "$3" = '{{{{.ID}}}}' ]; then printf '%s\n' "$daemon"; else printf '{{"id":"%s","os_type":"linux"}}\n' "$daemon"; fi;;
image) [ "$2" = inspect ]; printf '%s\n' '{image}';;
volume) [ "$2" = inspect ]; [ ! -f deny-home ]; if [ -f calls ] && [ -f change-home ]; then /bin/cat changed-volume.json; else printf '%s\n' '{volume}'; fi;;
create)
 printf '%s\n' "$@" > create-argv
 claim=''
 for arg in "$@"; do case "$arg" in dev.pithos.mount-claim=*) claim=${{arg#dev.pithos.mount-claim=}};; esac; done
 [ -n "$claim" ]; base=account/.pithos-worktree-admission-v1
 [ "$(/bin/cat "$base/registry/uses/receipts/$claim")" = creating-v1 ]
 grep -q '"phase":"create_open"' "$base/plain/$claim/state"
 if [ -f guard/inspection.json ]; then
   [ ! -f guard/exited ]
   /usr/bin/python3 -c 'import json,sys,pathlib; a=pathlib.Path(sys.argv[1]); c=sys.argv[2]; p=json.loads((a/"plain"/c/"state").read_text()); g=json.loads((a/"guards"/p["spec"]["guard_claim"]/"state").read_text()); assert g["consumer"]["claim"]==c and not g["consumer_closed"]' "$base" "$claim"
 fi
 printf 'create\n' >> calls
 printf '%s\n' "$claim" > claim
 if [ -f missing-id ]; then printf 'unknown\n'; else printf '%s\n' '{ID}'; fi
 if [ -f warning ]; then printf 'fixture warning\n' >&2; fi;;
container)
 if [ "$2" = ls ]; then
   if [ -f guard/inspection.json ] && [ "$6" = 'id={HOLDER}' ]; then if [ ! -f guard/removed ]; then printf '%s\n' '{HOLDER}'; fi; exit 0; fi
   [ "$3" = --all ] && [ "$4" = --no-trunc ] && [ "$5" = --filter ] && [ "$6" = 'id={ID}' ]
   if [ -f malformed-list ]; then printf 'malformed\n'; elif [ ! -f removed ]; then printf '%s\n' '{ID}'; fi
 elif [ "$2" = inspect ]; then
   if [ "$5" = '{HOLDER}' ]; then
    if [ -f guard/inspection.json ]; then
      /usr/bin/python3 -c 'import json,pathlib; p=pathlib.Path("guard"); v=json.loads((p/"inspection.json").read_text()); exited=(p/"exited").exists(); v["State"]["Status"]="exited" if exited else "running"; v["State"]["Running"]=not exited; print(json.dumps(v))'
    else printf '%s\n' '{holder}'; fi
   else
   [ "$5" = '{ID}' ]; [ -f calls ]; [ ! -f removed ]; claim=$(/bin/cat claim); base=account/.pithos-worktree-admission-v1
   if [ ! -f independent-inspect ]; then [ "$(/bin/cat "$base/registry/uses/receipts/$claim")" = '{ID}' ]; fi
   grep -Eq '"phase":"(created_closed|closed|removal_open)"' "$base/plain/$claim/state"
   /bin/cat created.json
   if [ -f replace-source ] && [ ! -d workspace-old ]; then mv workspace workspace-old; mkdir workspace; fi; fi
 elif [ "$2" = rm ] && [ "$3" = '{HOLDER}' ] && [ -f guard/inspection.json ]; then
   [ -f removed ] || [ ! -f calls ]
   /usr/bin/python3 guard/docker.py guard account '{HOLDER}' "$@"
 else exit 92; fi;;
rm) [ "$2" = '{ID}' ] && [ "$#" = 2 ] && [ ! -f removed ]
 claim=$(/bin/cat claim); base=account/.pithos-worktree-admission-v1
 grep -q '"phase":"removal_open"' "$base/plain/$claim/state"
 printf 'remove\n' >> calls
 if [ -f rm-noeffect ]; then exit 1; fi
 touch removed
 if [ -f rm-warning ]; then printf 'fixture lost response\n' >&2; exit 1; fi
 printf '%s\n' '{ID}';;
start) [ "$2" = -ai ] && [ "$3" = '{ID}' ] && [ "$#" = 3 ];
 claim=$(/bin/cat claim); base=account/.pithos-worktree-admission-v1
 grep -q '"phase":"attach_open"' "$base/plain/$claim/state"
 printf 'attach\n' >> calls
 if [ -f slow-attach ]; then exec /bin/sleep 3; fi
 exit 17;;
*) exit 91;;
esac
"#
            );
            let docker = root.join("bin/docker");
            fs::write(&docker, script).unwrap();
            fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
            let mut control = supervisor();
            let engine = Self::fresh_engine(&root, &mut control);
            Self {
                _tmp: tmp,
                root,
                workspace,
                _socket: socket,
                gate: Some(gate),
                engine,
                work: supervisor(),
                control,
            }
        }
        fn fresh_engine(root: &Path, control: &mut Supervisor) -> PlainEngine {
            let snapshot = PlainSnapshot::fixture(
                root.to_owned(),
                [
                    ("PATH".into(), "bin:/usr/bin:/bin".into()),
                    ("HOME".into(), root.as_os_str().to_owned()),
                    ("DOCKER_CONFIG".into(), "prefs".into()),
                ]
                .into_iter()
                .collect(),
            );
            PlainEngine::new(PlainSelection::discover(snapshot, control).unwrap())
        }
        fn reopen_gate(&mut self) -> TransitionGate {
            self.engine = Self::fresh_engine(&self.root, &mut self.control);
            TransitionGate::reopen_active_fixture(&self.root.join("account")).unwrap()
        }
        fn mount_receipt(&self, claim: &str) -> PathBuf {
            self.root
                .join("account/.pithos-worktree-admission-v1/registry/uses/receipts")
                .join(claim)
        }
        fn prepare(&mut self) -> PlainCreate {
            self.prepare_with(Some(&[]), &[])
        }
        fn registered(&self, approve: bool) -> PathBuf {
            let primary = self.root.join("primary");
            fs::create_dir(&primary).unwrap();
            let git = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .current_dir(&primary)
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", &self.root)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "fixture Git: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            git(&["init", "-q", "--initial-branch=main"]);
            git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fixture",
            ]);
            git(&[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                self.workspace.to_str().unwrap(),
            ]);
            if approve {
                crate::worktree_trust::prepare_active_grant(self.gate.as_ref().unwrap(), &primary)
                    .unwrap()
                    .grant()
                    .unwrap();
            }
            primary
        }
        fn prepare_with(&mut self, pi_args: Option<&[String]>, cmd: &[String]) -> PlainCreate {
            let request = RunRequest {
                image_tag: "pithos:demo",
                project: "demo",
                workspace: &self.workspace,
                session_root: None,
                pithos_repo: None,
                extensions_manifest: None,
                environment: Default::default(),
                command: cmd,
            };
            PlainCreate::prepare(
                self.gate.take().unwrap(),
                &mut self.engine,
                &mut self.control,
                request,
                pi_args,
                &[],
                HOLDER,
                42,
            )
            .unwrap()
        }
        fn establish_guard(&mut self) -> (ActiveGuard, Value) {
            use crate::docker::host_guard::{
                GuardSpec, active_owner::tests::Fixture as GuardFixture,
            };
            use crate::worktree_trust::guard_run::GuardOwner;
            let root = self.root.join("guard");
            fs::create_dir(&root).unwrap();
            let origin = self.engine.origin(&mut self.control).unwrap();
            let image = ImmutableImageId::new(IMAGE).unwrap();
            let mut docker = GuardFixture::with_holder(
                &root,
                &self.root.join("account"),
                HOLDER.into(),
                "fixture-daemon",
                origin,
                image.clone(),
            );
            let spec = GuardSpec {
                name: "pithos-holder".into(),
                image: IMAGE.into(),
                network_options: vec![
                    "--network=bridge".into(),
                    "--hostname".into(),
                    "pithos-demo".into(),
                ],
                labels: vec![],
                allowed_ports: Default::default(),
            };
            let gate = self.gate.as_ref().unwrap();
            let mut guard = ActiveGuard::prepare_selected(
                gate,
                &mut docker,
                &spec,
                GuardOwner::Plain,
                Shutdown::new(),
                &[],
            )
            .unwrap();
            guard.start_holder(&mut docker).unwrap();
            guard.establish(gate, &mut docker).unwrap();
            let observed = docker.inspection();
            fs::write(
                root.join("inspection.json"),
                serde_json::to_vec(&observed).unwrap(),
            )
            .unwrap();
            (guard, observed)
        }
        fn prepare_with_guard(
            &mut self,
            guard: &mut Option<ActiveGuard>,
        ) -> io::Result<PlainCreate> {
            let request = RunRequest {
                image_tag: "pithos:demo",
                project: "demo",
                workspace: &self.workspace,
                session_root: None,
                pithos_repo: None,
                extensions_manifest: None,
                environment: Default::default(),
                command: &[],
            };
            PlainCreate::prepare_guarded(
                &mut self.gate,
                &mut self.engine,
                &mut self.control,
                request,
                Some(&[]),
                &[],
                guard,
                42,
            )
        }
        fn inspection(&self, owner: &PlainCreate) -> serde_json::Value {
            json!({"Id":ID,"Name":"/pithos-demo-42","Image":IMAGE,
                "State":{"Status":"created","Running":false,"Paused":false,"Restarting":false,"Dead":false,"Error":""},
                "Config":{"Image":IMAGE,"User":"501:20","Entrypoint":["/usr/bin/tini","--","/usr/local/bin/entrypoint.sh"],"Cmd":["pi-launch"],"WorkingDir":self.workspace,"Labels":{"dev.pithos.mount-claim":owner.claim()},"Volumes":null,"Tty":true,"OpenStdin":true,"AttachStdin":true,"AttachStdout":true,"AttachStderr":true,"StdinOnce":true,"Env":["COLORTERM=truecolor","GIT_CONFIG_COUNT=1","GIT_CONFIG_KEY_0=safe.directory",format!("GIT_CONFIG_VALUE_0={}",self.workspace.display())]},
                "HostConfig":{"AutoRemove":false,"Privileged":false,"ReadonlyRootfs":false,"NetworkMode":format!("container:{HOLDER}"),"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"PidMode":"","IpcMode":"private","UsernsMode":"","ExtraHosts":null,"Binds":null,"VolumesFrom":null,"Tmpfs":null,"Mounts":[{"Type":"volume","Source":VOLUME,"Target":"/home/pi"},{"Type":"bind","Source":self.workspace,"Target":self.workspace}]},
                "Mounts":[{"Type":"volume","Name":VOLUME,"Driver":"local","Source":MOUNTPOINT,"Destination":"/home/pi","RW":true,"Mode":"","Propagation":""},{"Type":"bind","Source":self.workspace,"Destination":self.workspace,"RW":true,"Mode":"","Propagation":"rprivate"}]
            })
        }
        fn write_inspection(&self, value: &serde_json::Value) {
            fs::write(
                self.root.join("created.json"),
                serde_json::to_vec(value).unwrap(),
            )
            .unwrap();
        }
    }
    #[test]
    fn guarded_plain_owner_keeps_holder_until_exact_consumer_settlement() {
        use crate::docker::host_guard::{GuardSpec, active_owner::tests::Fixture as GuardFixture};
        use crate::worktree_trust::guard_run::GuardOwner;
        for mode in ["success", "precreate-failure", "prepare-failure"] {
            let mut f = Fixture::new();
            let gate = f.gate.take().unwrap();
            let root = f.root.join("guard");
            fs::create_dir(&root).unwrap();
            let origin = f.engine.origin(&mut f.control).unwrap();
            let image = ImmutableImageId::new(IMAGE).unwrap();
            let mut guard_docker = GuardFixture::with_holder(
                &root,
                &f.root.join("account"),
                HOLDER.into(),
                "fixture-daemon",
                origin,
                image.clone(),
            );
            let spec = GuardSpec {
                name: "pithos-holder".into(),
                image: IMAGE.into(),
                network_options: vec![
                    "--network=bridge".into(),
                    "--hostname".into(),
                    "pithos-demo".into(),
                ],
                labels: vec![],
                allowed_ports: Default::default(),
            };
            let mut guard = ActiveGuard::prepare(
                &gate,
                &mut guard_docker,
                &spec,
                &image,
                &"c".repeat(64),
                &json!(null),
                GuardOwner::Plain,
                Shutdown::new(),
                &[],
            )
            .unwrap();
            guard.start_holder(&mut guard_docker).unwrap();
            guard.establish(&gate, &mut guard_docker).unwrap();
            let observation = guard_docker.inspection();
            fs::write(
                root.join("inspection.json"),
                serde_json::to_vec(&observation).unwrap(),
            )
            .unwrap();
            let claim = guard.claim().to_owned();
            let mut guard = Some(guard);
            let request = RunRequest {
                image_tag: "pithos:demo",
                project: "demo",
                workspace: &f.workspace,
                session_root: None,
                pithos_repo: None,
                extensions_manifest: None,
                environment: Default::default(),
                command: &[],
            };
            let mut gate = Some(gate);
            if mode == "prepare-failure" {
                fs::write(f.root.join("deny-home"), b"").unwrap();
            }
            let result = PlainCreate::prepare_guarded(
                &mut gate,
                &mut f.engine,
                &mut f.control,
                request,
                Some(&[]),
                &[],
                &mut guard,
                42,
            );
            if mode == "prepare-failure" {
                assert!(result.is_err() && gate.is_some() && guard.is_some());
                assert!(!root.join("exited").exists());
                let file = fs::File::open(f.root.join("account")).unwrap();
                assert!(fs2::FileExt::try_lock_exclusive(&file).is_err());
                fs::remove_file(f.root.join("deny-home")).unwrap();
                let guard = guard.as_mut().unwrap();
                assert!(
                    guard
                        .ready_holder(&mut PlainGuardDocker {
                            engine: &mut f.engine,
                            control: &mut f.control
                        })
                        .is_err()
                );
                guard
                    .cleanup(
                        gate.as_ref().unwrap(),
                        &mut PlainGuardDocker {
                            engine: &mut f.engine,
                            control: &mut f.control,
                        },
                    )
                    .unwrap();
                assert!(root.join("removed").exists());
                assert!(fs2::FileExt::try_lock_exclusive(&file).is_err());
                drop(gate);
                fs2::FileExt::try_lock_exclusive(&file).unwrap();
                continue;
            }
            let mut owner = result.unwrap();
            assert!(guard.is_none() && gate.is_none());
            assert_eq!(
                owner.run.spec().guard_claim.as_deref(),
                Some(claim.as_str())
            );
            assert!(
                owner
                    .finish_guard_after_consumer(&mut f.engine, &mut f.control)
                    .is_err()
            );
            assert!(!root.join("exited").exists());
            f.write_inspection(&f.inspection(&owner));
            if mode == "precreate-failure" {
                let mut bad = observation.clone();
                bad["Config"]["User"] = json!("unexpected");
                fs::write(
                    root.join("inspection.json"),
                    serde_json::to_vec(&bad).unwrap(),
                )
                .unwrap();
                assert!(
                    owner
                        .create_once(&mut f.engine, &mut f.work, &mut f.control)
                        .is_err()
                );
                assert!(owner.no_spawn && !f.root.join("calls").exists());
                fs::write(
                    root.join("inspection.json"),
                    serde_json::to_vec(&observation).unwrap(),
                )
                .unwrap();
                owner.settle_no_spawn().unwrap();
            } else {
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .unwrap();
                assert!(owner.verified());
                assert!(
                    owner
                        .finish_guard_after_consumer(&mut f.engine, &mut f.control)
                        .is_err()
                );
                owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
                assert!(f.root.join("removed").exists());
            }
            assert!(!root.join("exited").exists());
            assert!(owner.finish_home_after_helpers_closed().is_err());
            owner
                .finish_guard_after_consumer(&mut f.engine, &mut f.control)
                .unwrap();
            assert!(root.join("exited").exists() && root.join("removed").exists());
            owner.finish_home_after_helpers_closed().unwrap();
        }
    }
    #[test]
    fn reopened_guarded_plain_owner_requires_durable_guard_closure_before_home_settlement() {
        for lost_closure in [false, true] {
            let mut f = Fixture::new();
            let (guard, _) = f.establish_guard();
            let mut owner = f.prepare_with_guard(&mut Some(guard)).unwrap();
            f.write_inspection(&f.inspection(&owner));
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
            let claim = owner.claim().to_owned();
            if lost_closure {
                let guard = owner.guard.as_mut().unwrap();
                guard.observe_plain_closed(&owner.run).unwrap();
                crate::worktree_trust::fail_next_replacement();
                assert!(
                    guard
                        .cleanup(
                            &owner._gate,
                            &mut PlainGuardDocker {
                                engine: &mut f.engine,
                                control: &mut f.control
                            }
                        )
                        .is_err()
                );
                assert!(f.root.join("guard/exited").exists());
            } else {
                owner
                    .finish_guard_after_consumer(&mut f.engine, &mut f.control)
                    .unwrap();
            }
            drop(owner);
            let gate = f.reopen_gate();
            let mut recovery = recovery::PlainRecovery::reopen(&gate, &claim).unwrap();
            recovery
                .recover_mounts(&mut f.engine, &mut f.control)
                .unwrap();
            assert!(recovery.finish_home_after_helpers_closed().is_err());
            let settled = recovery.finish_guard_after_consumer(&mut f.engine, &mut f.control);
            assert_eq!(settled.is_ok(), !lost_closure);
            assert_eq!(
                recovery.finish_home_after_helpers_closed().is_ok(),
                !lost_closure
            );
            assert_eq!(recovery.run().home_settled(), !lost_closure);
        }
    }
    #[test]
    fn plain_create_retains_uncertain_id_and_rejects_disagreeing_inspection() {
        for (pointer, wrong) in [
            ("/Config/Image", json!("other")),
            ("/Config/Cmd", json!(["other"])),
            ("/Config/Tty", json!(false)),
            ("/HostConfig/NetworkMode", json!("none")),
            ("/HostConfig/Mounts/1/ReadOnly", json!(true)),
            ("/Mounts/1/RW", json!(false)),
            ("/Config/Volumes", json!([])),
            ("/Config/Env/0", json!(5)),
            ("/State/Running", json!(true)),
        ] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            let mut inspection = f.inspection(&owner);
            if pointer == "/HostConfig/Mounts/1/ReadOnly" {
                inspection["HostConfig"]["Mounts"][1]["ReadOnly"] = wrong;
            } else {
                *inspection.pointer_mut(pointer).unwrap() = wrong;
            }
            f.write_inspection(&inspection);
            assert!(
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .is_err(),
                "accepted mismatched {pointer}"
            );
            assert!(!owner.verified());
            assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
            assert!(
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .is_err()
            );
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\n"
            );
        }
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        fs::write(f.root.join("missing-id"), b"").unwrap();
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(owner.phase(), &PlainPhase::CreateOpen);
        assert!(!owner.verified());
        assert!(owner.confirmed_id.is_none());
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
    }

    #[test]
    fn plain_create_distinguishes_pre_exec_cancellation_and_changed_home() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        let shutdown = Shutdown::new();
        shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        f.work = Supervisor::new(Limits::default(), shutdown).unwrap();
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert!(owner.no_spawn);
        assert_eq!(owner.phase(), &PlainPhase::NotSpawned);
        assert!(!f.root.join("calls").exists());
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        fs::write(f.root.join("change-home"), b"").unwrap();
        fs::write(f.root.join("changed-volume.json"),serde_json::to_vec(&json!({"name":VOLUME,"driver":"local","scope":"local","options":null,"mountpoint":MOUNTPOINT,"created_at":"different"})).unwrap()).unwrap();
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
        assert!(!owner.verified());
    }

    #[test]
    fn plain_prepare_retains_exact_home_association_on_publication_failure() {
        for fault in ["before", "sync"] {
            let mut f = Fixture::new();
            ASSOC_FAULT.with(|value| value.set(Some(fault)));
            let mut owner = f.prepare();
            assert!(owner.no_spawn);
            assert!(!owner.verified());
            assert!(
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .is_err()
            );
            assert!(!f.root.join("calls").exists());
            owner.retry_startup_evidence().unwrap();
            assert_eq!(owner.phase(), &PlainPhase::NotSpawned);
            assert!(owner.run.home_marker().is_some());
            assert!(!f.root.join("calls").exists());
        }
    }

    #[test]
    fn plain_create_keeps_confirmed_id_even_when_create_emits_warning() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        fs::write(f.root.join("warning"), b"").unwrap();
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(owner.confirmed_id.as_deref(), Some(ID));
        assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
        assert!(!owner.verified());
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
    }

    #[test]
    fn plain_create_retries_positive_startup_evidence_without_replay() {
        for fault in ["receipt", "record"] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            f.write_inspection(&f.inspection(&owner));
            owner.publication_fault = Some(fault);
            assert!(
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .is_err()
            );
            assert_eq!(owner.confirmed_id.as_deref(), Some(ID));
            assert!(!owner.verified());
            assert_eq!(owner.phase(), &PlainPhase::CreateOpen);
            owner.retry_startup_evidence().unwrap();
            assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
            assert!(!owner.verified());
            assert!(
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .is_err()
            );
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\n"
            );
        }
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        crate::worktree_trust::fail_next_publication_sync();
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert!(owner.no_spawn);
        assert!(!f.root.join("calls").exists());
        owner.retry_startup_evidence().unwrap();
        assert_eq!(owner.phase(), &PlainPhase::NotSpawned);
        assert!(!f.root.join("calls").exists());
    }

    #[test]
    fn plain_create_confirms_registered_normal_and_raw_mounts_from_host_permission() {
        for (approved, raw, primary_view) in [
            (true, false, false),
            (true, true, false),
            (false, false, false),
            (true, false, true),
        ] {
            let mut f = Fixture::new();
            let primary = f.registered(approved);
            let common = primary.join(".git");
            if primary_view {
                f.workspace = primary;
            }
            let cmd = if raw { vec!["pi".to_owned()] } else { vec![] };
            let mut owner = f.prepare_with(if raw { None } else { Some(&[]) }, &cmd);
            let mut inspection = f.inspection(&owner);
            if raw {
                inspection["Config"]["Cmd"] = json!(["pi"]);
            }
            if approved && !raw {
                inspection["HostConfig"]["Mounts"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"Type":"bind","Source":common,"Target":common}));
                inspection["Mounts"].as_array_mut().unwrap().push(json!({"Type":"bind","Source":common,"Destination":common,"RW":true,"Mode":"","Propagation":"rprivate"}));
                if !primary_view {
                    inspection["Config"]["Env"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!(format!(
                            "PITHOS_LINKED_GIT_LAYOUT={}",
                            json!([f.workspace, common])
                        )));
                }
            }
            f.write_inspection(&inspection);
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            assert!(owner.verified());
            let argv = fs::read_to_string(f.root.join("create-argv")).unwrap();
            assert_eq!(
                argv.contains(&format!(
                    "\"source={}\",\"target={}\"",
                    common.display(),
                    common.display()
                )),
                approved && !raw
            );
            assert_eq!(
                argv.contains("PITHOS_LINKED_GIT_LAYOUT="),
                approved && !raw && !primary_view
            );
        }
    }

    #[test]
    fn plain_attach_owns_exact_id_until_real_local_reap_and_durable_closure() {
        use std::{
            fs::File,
            io::Read,
            os::{fd::FromRawFd, unix::process::CommandExt},
            time::{Duration, Instant},
        };
        const MODE: &str = "PITHOS_FIXTURE_PLAIN_PTY";
        const TEST: &str = "docker::run::active_owner::tests::plain_attach_owns_exact_id_until_real_local_reap_and_durable_closure";
        if std::env::var_os(MODE).is_some() {
            let mode = std::env::var(MODE).unwrap();
            let guarded = mode == "guarded-loss";
            let mut f = Fixture::new();
            let mut owner = if guarded {
                let (guard, _) = f.establish_guard();
                f.prepare_with_guard(&mut Some(guard)).unwrap()
            } else {
                f.prepare()
            };
            if guarded {
                fs::write(f.root.join("slow-attach"), b"").unwrap();
            }
            f.write_inspection(&f.inspection(&owner));
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            owner
                .start_attach(&mut f.engine, &mut f.control, Shutdown::new())
                .unwrap();
            assert_eq!(owner.phase(), &PlainPhase::AttachOpen(ID.into()));
            assert!(owner.publish_attach_closure().is_err());
            assert!(
                owner
                    .start_attach(&mut f.engine, &mut f.control, Shutdown::new())
                    .is_err()
            );
            let wait_failure = mode == "wait_error";
            if guarded {
                let deadline = Instant::now() + Duration::from_secs(1);
                while !fs::read_to_string(f.root.join("calls"))
                    .unwrap()
                    .contains("attach\n")
                {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(2));
                }
                owner.guard.as_mut().unwrap().abandon_start();
                assert!(
                    owner
                        .finish_guard_after_consumer(&mut f.engine, &mut f.control)
                        .is_err()
                );
                assert!(!f.root.join("guard/exited").exists());
            }
            if wait_failure {
                assert!(matches!(
                    owner.attached.as_mut().unwrap().poll_with_wait_failure(),
                    InteractivePoll::Running | InteractivePoll::UnresolvedReaping(_)
                ));
            }
            crate::worktree_trust::fail_next_publication_sync();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match owner.poll_attach() {
                    Ok(None) => {}
                    Err(_) => {
                        assert!(owner.attach_report.is_some());
                        break;
                    }
                    Ok(Some(_)) => panic!("expected closure sync fault"),
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(owner.phase(), &PlainPhase::AttachOpen(ID.into()));
            let report = owner.poll_attach().unwrap().unwrap();
            if guarded {
                assert!(matches!(report.outcome, Outcome::Stopped { .. }));
                assert!(!f.root.join("guard/exited").exists());
            } else if wait_failure {
                assert!(report.wait_error.is_some());
                assert!(
                    matches!(report.outcome,Outcome::Stopped{status,..} if status.code()==Some(17))
                );
            } else {
                assert!(
                    matches!(report.outcome,Outcome::Exited(status) if status.code()==Some(17))
                );
            }
            assert_eq!(owner.phase(), &PlainPhase::Closed(ID.into()));
            // A finished CLI is not a stopped container (e.g. Docker detach).
            let mut running = f.inspection(&owner);
            running["State"]["Status"] = json!("running");
            running["State"]["Running"] = json!(true);
            f.write_inspection(&running);
            assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
            assert!(!owner.run.mounts_settled());
            assert!(!owner.run.home_settled());
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\nattach\n"
            );
            let mut stopped = f.inspection(&owner);
            stopped["State"]["Status"] = json!("exited");
            f.write_inspection(&stopped);
            owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
            assert_eq!(owner.phase(), &PlainPhase::Removed(ID.into()));
            assert!(owner.run.mounts_settled());
            assert!(!owner.run.home_settled());
            if guarded {
                assert!(owner.finish_home_after_helpers_closed().is_err());
                owner
                    .finish_guard_after_consumer(&mut f.engine, &mut f.control)
                    .unwrap();
                assert!(f.root.join("guard/removed").exists());
            }
            // Generated fixture has no additional home consumer.
            owner.finish_home_after_helpers_closed().unwrap();
            assert!(owner.run.home_settled());
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\nattach\nremove\n"
            );
            return;
        }
        for mode in ["normal", "wait_error", "guarded-loss"] {
            let (mut master, mut slave) = (-1, -1);
            // SAFETY: valid output slots, optional openpty output buffers omitted.
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            // SAFETY: these new open descriptors have exactly one owner.
            let (mut master_file, slave_file) =
                unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
            for fd in [master, slave] {
                assert_ne!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    -1
                );
            }
            assert_ne!(
                unsafe { libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) },
                -1
            );
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .env(MODE, mode)
                .stdin(slave_file.try_clone().unwrap())
                .stdout(slave_file.try_clone().unwrap())
                .stderr(slave_file);
            // SAFETY: only async-signal-safe session/terminal setup in the child.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command.spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut output = Vec::new();
            loop {
                let mut bytes = [0; 4096];
                for _ in 0..16 {
                    match master_file.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(n) => output.extend_from_slice(&bytes[..n]),
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.raw_os_error() == Some(libc::EIO) =>
                        {
                            break;
                        }
                        Err(e) => panic!("PTY read: {e}"),
                    }
                }
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "{}", String::from_utf8_lossy(&output));
                    break;
                }
                if Instant::now() >= deadline || output.len() > 128 * 1024 {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "PTY fixture did not complete: {}",
                        String::from_utf8_lossy(&output)
                    );
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn plain_failed_final_admission_verification_can_settle_known_container() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        fs::write(f.root.join("replace-source"), b"").unwrap();
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
        assert!(!owner.verified());
        assert!(owner.pending.is_none());
        assert!(
            owner
                .start_attach(&mut f.engine, &mut f.control, Shutdown::new())
                .is_err()
        );
        owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
        assert!(owner.run.mounts_settled());
        owner.finish_home_after_helpers_closed().unwrap();
        assert!(owner.run.home_settled());
    }

    #[test]
    fn plain_cleanup_reconciles_uncertain_attach_barrier_before_removal() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        owner.publication_fault = Some("attach");
        assert!(
            owner
                .start_attach(&mut f.engine, &mut f.control, Shutdown::new())
                .is_err()
        );
        assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
        assert!(owner.attach_no_spawn);
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
        owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
        assert!(owner.run.mounts_settled());
        assert_eq!(owner.phase(), &PlainPhase::Removed(ID.into()));
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\nremove\n"
        );
    }

    #[test]
    fn released_closed_plain_run_recovers_exact_final_consumer_without_home_completion() {
        use recovery::PlainRecovery;
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        let claim = owner.claim().to_owned();
        let gate = TransitionGate::reopen_active_fixture(&f.root.join("account")).unwrap();
        assert!(PlainRecovery::reopen(&gate, &claim).is_err());
        drop(owner);
        let mut recovery = PlainRecovery::reopen(&gate, &claim).unwrap();
        recovery
            .recover_mounts(&mut f.engine, &mut f.control)
            .unwrap();
        assert_eq!(recovery.run().phase(), &PlainPhase::Removed(ID.into()));
        assert!(recovery.run().mounts_settled());
        assert!(!recovery.run().home_settled());
        assert!(
            !f.root
                .join("account/.pithos-worktree-admission-v1/registry/uses")
                .join(&claim)
                .exists()
        );
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\nremove\n"
        );
    }

    #[test]
    fn released_plain_run_recovers_positive_startup_gaps_without_another_create() {
        use recovery::PlainRecovery;
        for mode in ["prepared", "no-spawn", "receipt-gap"] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            f.write_inspection(&f.inspection(&owner));
            if mode == "no-spawn" {
                let shutdown = Shutdown::new();
                shutdown.request(crate::lifecycle::ShutdownReason::Requested);
                f.work = Supervisor::new(Limits::default(), shutdown).unwrap();
                assert!(
                    owner
                        .create_once(&mut f.engine, &mut f.work, &mut f.control)
                        .is_err()
                );
                assert_eq!(owner.phase(), &PlainPhase::NotSpawned);
            } else if mode == "receipt-gap" {
                owner.publication_fault = Some("record-before");
                assert!(
                    owner
                        .create_once(&mut f.engine, &mut f.work, &mut f.control)
                        .is_err()
                );
                assert_eq!(owner.phase(), &PlainPhase::CreateOpen);
            }
            let claim = owner.claim().to_owned();
            drop(owner);
            let gate = f.reopen_gate();
            if mode != "receipt-gap" {
                fs::write(f.root.join("deny-info"), b"").unwrap();
            }
            let mut recovered = PlainRecovery::reopen(&gate, &claim).unwrap();
            recovered
                .recover_mounts(&mut f.engine, &mut f.control)
                .unwrap();
            assert!(recovered.run().mounts_settled());
            assert!(!recovered.run().home_settled());
            recovered.finish_home_after_helpers_closed().unwrap();
            assert!(recovered.run().home_settled());
            if mode == "receipt-gap" {
                assert_eq!(recovered.run().phase(), &PlainPhase::Removed(ID.into()));
                assert_eq!(
                    fs::read_to_string(f.root.join("calls")).unwrap(),
                    "create\nremove\n"
                );
            } else {
                assert_eq!(recovered.run().phase(), &PlainPhase::NotSpawned);
                assert!(!f.root.join("calls").exists());
            }
        }
    }

    #[test]
    fn released_no_exec_final_consumer_settles_mounts_but_keeps_unproved_home_debt() {
        use crate::worktree_trust::mounts::HostBind;
        use recovery::PlainRecovery;
        for mode in ["missing-marker", "association-gap", "wrong-origin"] {
            let mut f = Fixture::new();
            let gate = f.gate.take().unwrap();
            let origin = f.engine.origin(&mut f.control).unwrap();
            let pending = AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(&[HostBind::same_path(&f.workspace)], Some(origin.clone()))
                .unwrap();
            let claim = pending.claim().to_owned();
            let home_root = gate.active_home_root().unwrap();
            let volume = VolumeName::new(VOLUME).unwrap();
            let spec = PlainRunSpec {
                claim: claim.clone(),
                origin: if mode == "wrong-origin" {
                    EngineOrigin::new([9; 32], "other-daemon".into()).unwrap()
                } else {
                    origin
                },
                image: IMAGE.into(),
                home: VOLUME.into(),
                holder: HOLDER.into(),
                guard_claim: None,
                name: "pithos-demo-42".into(),
                home_root: home_root.clone(),
            };
            let mut run = PlainRun::prepare(&gate, spec).unwrap();
            let sibling =
                ActivePlainHomeUse::acquire(&home_root, &volume, &"e".repeat(64)).unwrap();
            let sibling_ref = sibling.reference(&volume, &"e".repeat(64)).unwrap();
            drop(sibling);
            if mode == "association-gap" {
                drop(ActivePlainHomeUse::acquire(&home_root, &volume, &claim).unwrap());
            }
            if mode == "wrong-origin" {
                run.advance(PlainPhase::NotSpawned).unwrap();
            }
            drop(run);
            drop(pending);
            let mut recovery = PlainRecovery::reopen(&gate, &claim).unwrap();
            fs::write(f.root.join("deny-info"), b"").unwrap();
            if mode == "wrong-origin" {
                assert!(
                    recovery
                        .recover_mounts(&mut f.engine, &mut f.control)
                        .is_err()
                );
                assert!(!recovery.run().mounts_settled());
                assert!(f.mount_receipt(&claim).exists());
            } else {
                recovery
                    .recover_mounts(&mut f.engine, &mut f.control)
                    .unwrap();
                assert!(recovery.run().mounts_settled());
                assert!(!recovery.run().home_settled());
                let result = recovery.finish_home_after_helpers_closed();
                if mode == "association-gap" {
                    result.unwrap();
                    assert!(recovery.run().home_settled());
                } else {
                    assert!(result.is_err());
                    assert!(!recovery.run().home_settled());
                }
            }
            // Exact recovery neither consumes nor bulk-clears unrelated debt.
            let key = fs::read_dir(&home_root)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert!(
                key.join("uses")
                    .join(format!("plain-{}", "e".repeat(64)))
                    .is_file()
            );
            ActivePlainHomeUse::recover_closed(&sibling_ref).unwrap();
            assert!(!f.root.join("calls").exists());
        }
    }

    #[test]
    fn released_plain_run_never_infers_local_closure_from_empty_listing() {
        use recovery::PlainRecovery;
        for mode in ["unknown-create", "lost-attach"] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            f.write_inspection(&f.inspection(&owner));
            if mode == "unknown-create" {
                fs::write(f.root.join("missing-id"), b"").unwrap();
                assert!(
                    owner
                        .create_once(&mut f.engine, &mut f.work, &mut f.control)
                        .is_err()
                );
                assert_eq!(owner.phase(), &PlainPhase::CreateOpen);
            } else {
                owner
                    .create_once(&mut f.engine, &mut f.work, &mut f.control)
                    .unwrap();
                owner
                    .run
                    .advance(PlainPhase::AttachOpen(ID.into()))
                    .unwrap();
            }
            let claim = owner.claim().to_owned();
            drop(owner);
            let gate = f.reopen_gate();
            fs::write(f.root.join("removed"), b"").unwrap();
            let mut recovery = PlainRecovery::reopen(&gate, &claim).unwrap();
            assert!(
                recovery
                    .recover_mounts(&mut f.engine, &mut f.control)
                    .is_err()
            );
            assert!(recovery.finish_home_after_helpers_closed().is_err());
            assert!(!recovery.run().mounts_settled());
            assert!(f.mount_receipt(&claim).exists());
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\n"
            );
        }
    }

    #[test]
    fn released_plain_removal_never_replays_uncertain_rm() {
        use recovery::PlainRecovery;
        for mode in ["live-rm", "barrier-only"] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            f.write_inspection(&f.inspection(&owner));
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            if mode == "live-rm" {
                fs::write(f.root.join("rm-noeffect"), b"").unwrap();
            } else {
                crate::worktree_trust::fail_next_publication_sync();
            }
            assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
            let claim = owner.claim().to_owned();
            drop(owner);
            let gate = f.reopen_gate();
            let expected = if mode == "live-rm" {
                "create\nremove\n"
            } else {
                "create\n"
            };
            let mut recovery = PlainRecovery::reopen(&gate, &claim).unwrap();
            assert_eq!(recovery.run().phase(), &PlainPhase::RemovalOpen(ID.into()));
            assert!(
                recovery
                    .recover_mounts(&mut f.engine, &mut f.control)
                    .is_err()
            );
            assert_eq!(fs::read_to_string(f.root.join("calls")).unwrap(), expected);
            fs::write(f.root.join("removed"), b"").unwrap();
            recovery
                .recover_mounts(&mut f.engine, &mut f.control)
                .unwrap();
            assert!(recovery.run().mounts_settled());
            assert_eq!(fs::read_to_string(f.root.join("calls")).unwrap(), expected);
        }
    }

    #[test]
    fn released_plain_cleanup_refuses_wrong_origin_or_disagreeing_exact_consumer() {
        use recovery::PlainRecovery;
        for mode in ["engine", "running", "label", "image", "list"] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            f.write_inspection(&f.inspection(&owner));
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            let mut observed = f.inspection(&owner);
            match mode {
                "engine" => fs::write(f.root.join("other-daemon"), b"").unwrap(),
                "running" => {
                    observed["State"]["Status"] = json!("running");
                    observed["State"]["Running"] = json!(true);
                }
                "label" => {
                    observed["Config"]["Labels"]["dev.pithos.mount-claim"] = json!("e".repeat(64))
                }
                "image" => observed["Image"] = json!(format!("sha256:{}", "e".repeat(64))),
                "list" => fs::write(f.root.join("malformed-list"), b"").unwrap(),
                _ => unreachable!(),
            };
            f.write_inspection(&observed);
            let claim = owner.claim().to_owned();
            drop(owner);
            let gate = f.reopen_gate();
            let mut recovery = PlainRecovery::reopen(&gate, &claim).unwrap();
            assert!(
                recovery
                    .recover_mounts(&mut f.engine, &mut f.control)
                    .is_err()
            );
            assert!(!recovery.run().mounts_settled());
            assert!(f.mount_receipt(&claim).exists());
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\n"
            );
        }
    }

    #[test]
    fn retained_plain_cleanup_rechecks_durable_receipt_before_rm() {
        use recovery::PlainRecovery;
        for recovered in [false, true] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            let stopped = f.inspection(&owner);
            f.write_inspection(&stopped);
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            let claim = owner.claim().to_owned();
            let mut running = stopped.clone();
            running["State"]["Status"] = json!("running");
            running["State"]["Running"] = json!(true);
            f.write_inspection(&running);
            fs::write(f.root.join("independent-inspect"), b"").unwrap();
            if recovered {
                drop(owner);
                let gate = f.reopen_gate();
                let mut owner = PlainRecovery::reopen(&gate, &claim).unwrap();
                assert!(owner.recover_mounts(&mut f.engine, &mut f.control).is_err());
                fs::write(f.mount_receipt(&claim), "e".repeat(64)).unwrap();
                f.write_inspection(&stopped);
                assert!(owner.recover_mounts(&mut f.engine, &mut f.control).is_err());
                assert_eq!(
                    fs::read_to_string(f.root.join("calls")).unwrap(),
                    "create\n"
                );
                fs::write(f.mount_receipt(&claim), ID).unwrap();
                owner.recover_mounts(&mut f.engine, &mut f.control).unwrap();
                assert!(owner.run().mounts_settled());
            } else {
                assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
                fs::write(f.mount_receipt(&claim), "e".repeat(64)).unwrap();
                f.write_inspection(&stopped);
                assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
                assert_eq!(
                    fs::read_to_string(f.root.join("calls")).unwrap(),
                    "create\n"
                );
                fs::write(f.mount_receipt(&claim), ID).unwrap();
                owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
                assert!(owner.run.mounts_settled());
            }
        }
    }

    #[test]
    fn released_removed_plain_run_requires_matching_receipt_when_reconfirming_deletion() {
        use recovery::PlainRecovery;
        for mode in ["missing", "matching", "contradictory"] {
            let mut f = Fixture::new();
            let mut owner = f.prepare();
            f.write_inspection(&f.inspection(&owner));
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .unwrap();
            let origin = owner.run.spec().origin.clone();
            remove_exact_closed(
                &mut owner.run,
                &mut owner.removal_attempted,
                owner.pending.as_ref(),
                &mut f.engine,
                &mut f.control,
                &origin,
            )
            .unwrap();
            owner
                .pending
                .as_mut()
                .unwrap()
                .settle_closed(&origin, |args| f.engine.query(&mut f.control, args))
                .unwrap();
            let claim = owner.claim().to_owned();
            drop(owner);
            let receipt = f.mount_receipt(&claim);
            assert!(!receipt.exists());
            if mode != "missing" {
                fs::write(
                    &receipt,
                    if mode == "matching" {
                        ID.to_owned()
                    } else {
                        "e".repeat(64)
                    },
                )
                .unwrap();
                fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let gate = f.reopen_gate();
            let mut recovery = PlainRecovery::reopen(&gate, &claim).unwrap();
            let result = recovery.recover_mounts(&mut f.engine, &mut f.control);
            if mode == "contradictory" {
                assert!(result.is_err());
                assert!(!recovery.run().mounts_settled());
                assert!(receipt.exists());
            } else {
                result.unwrap();
                assert!(recovery.run().mounts_settled());
                assert!(!receipt.exists());
            }
            assert_eq!(
                fs::read_to_string(f.root.join("calls")).unwrap(),
                "create\nremove\n"
            );
        }
    }

    #[test]
    fn plain_removal_publishes_a_durable_attempt_barrier_before_rm() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        fs::write(f.root.join("rm-noeffect"), b"").unwrap();
        assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
        let state = f
            .root
            .join("account/.pithos-worktree-admission-v1/plain")
            .join(owner.claim())
            .join("state");
        let value: Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        assert_eq!(value["phase"]["phase"], "removal_open");
        assert_eq!(value["phase"]["id"], ID);
        assert!(!owner.run.mounts_settled());
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\nremove\n"
        );
    }

    #[test]
    fn plain_uncertain_removal_keeps_debt_and_reobserves_without_replay() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        fs::write(f.root.join("rm-noeffect"), b"").unwrap();
        assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
        assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
        assert!(!owner.run.mounts_settled());
        assert!(owner.finish_home_after_helpers_closed().is_err());
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\nremove\n"
        );
        // Simulate later positive original-engine absence, not a retry of rm.
        fs::write(f.root.join("removed"), b"").unwrap();
        crate::worktree_trust::fail_next_publication_sync();
        assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
        assert!(!owner.run.mounts_settled());
        owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
        assert!(owner.run.mounts_settled());
        crate::worktree_trust::fail_next_publication_sync();
        assert!(owner.finish_home_after_helpers_closed().is_err());
        assert!(!owner.run.home_settled());
        owner.finish_home_after_helpers_closed().unwrap();
        assert!(owner.run.home_settled());
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\nremove\n"
        );
    }

    #[test]
    fn plain_positive_no_spawn_settles_mounts_before_exact_home_debt() {
        let mut f = Fixture::new();
        ASSOC_FAULT.with(|value| value.set(Some("before")));
        let mut owner = f.prepare();
        assert!(owner.finish_home_after_helpers_closed().is_err());
        owner.settle_no_spawn().unwrap();
        assert_eq!(owner.phase(), &PlainPhase::NotSpawned);
        assert!(owner.run.mounts_settled());
        assert!(!owner.run.home_settled());
        owner.finish_home_after_helpers_closed().unwrap();
        owner.finish_home_after_helpers_closed().unwrap();
        assert!(owner.run.home_settled());
        assert!(
            !f.root
                .join("account/.pithos-worktree-admission-v1/registry/uses")
                .join(owner.claim())
                .exists()
        );
        assert!(!f.root.join("calls").exists());
    }

    #[test]
    fn plain_closed_container_removal_requires_stopped_exact_id_and_durable_absence() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        let mut running = f.inspection(&owner);
        running["State"]["Status"] = json!("running");
        running["State"]["Running"] = json!(true);
        f.write_inspection(&running);
        assert!(owner.remove_closed(&mut f.engine, &mut f.control).is_err());
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
        assert!(
            owner
                .start_attach(&mut f.engine, &mut f.control, Shutdown::new())
                .is_err()
        );
        f.write_inspection(&f.inspection(&owner));
        fs::write(f.root.join("rm-warning"), b"").unwrap();
        owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
        assert_eq!(owner.phase(), &PlainPhase::Removed(ID.into()));
        owner.remove_closed(&mut f.engine, &mut f.control).unwrap();
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\nremove\n"
        );
        assert!(owner.run.mounts_settled());
        assert!(!owner.run.home_settled());
        assert!(
            !f.root
                .join("account/.pithos-worktree-admission-v1/registry/uses")
                .join(owner.claim())
                .exists()
        );
    }

    #[test]
    fn plain_attach_failure_before_spawn_keeps_positive_local_closure() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        let shutdown = Shutdown::new();
        shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        assert!(
            owner
                .start_attach(&mut f.engine, &mut f.control, shutdown)
                .is_err()
        );
        assert_eq!(owner.phase(), &PlainPhase::Closed(ID.into()));
        assert!(
            owner
                .start_attach(&mut f.engine, &mut f.control, Shutdown::new())
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
    }

    #[test]
    fn plain_create_is_fenced_and_inspected_before_attach() {
        let mut f = Fixture::new();
        let mut owner = f.prepare();
        f.write_inspection(&f.inspection(&owner));
        assert_eq!(owner.phase(), &PlainPhase::Prepared);
        assert!(!f.root.join("calls").exists());
        owner
            .create_once(&mut f.engine, &mut f.work, &mut f.control)
            .unwrap();
        assert_eq!(owner.phase(), &PlainPhase::CreatedClosed(ID.into()));
        assert!(owner.verified());
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
        assert!(
            owner
                .create_once(&mut f.engine, &mut f.work, &mut f.control)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(f.root.join("calls")).unwrap(),
            "create\n"
        );
    }
}
