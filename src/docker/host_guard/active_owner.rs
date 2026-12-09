//! Split-create owner for the fixed network holder and rules helper.
//! The parent keeps this owner across errors; Drop is not a removal proof.
use super::{
    Canary, Facts, GuardSpec, HOST_NAME, Probe, START_TIMEOUT, STOP_TIMEOUT,
    active_plan::{CLAIM_LABEL, GuardPlan},
    blocked_addresses, exec_args, host_addresses, render,
};
use crate::{
    broker::resources::full_id,
    docker::{ImmutableImageId, selection::plain::PlainEngine},
    lifecycle::{Error as ProcessError, Limits, Outcome, Poll, Report, Shutdown, Supervisor},
    worktree_trust::{
        admission::{AdmissionTxn, EngineOrigin, PendingUse, ReservedOrdinary},
        guard_run::{GuardOwner, GuardRun, GuardSpec as RecordSpec, MemberKind},
        plain_run::{PlainPhase, PlainRun},
        transition::TransitionGate,
    },
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    io,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

/// Only the guard's fixed host operations use this borrowed engine seam.
/// Implementations keep the already captured selection and bracket queries.
pub(in crate::docker) trait GuardDocker {
    fn origin(&mut self) -> io::Result<EngineOrigin>;
    fn query(&mut self, args: &[&str]) -> io::Result<Vec<u8>>;
    fn command(&mut self, args: &[OsString]) -> io::Result<Command>;
    #[cfg(test)]
    fn verify_associated_startup(&self) -> io::Result<()> {
        Ok(())
    }
    #[cfg(test)]
    fn verify_associated_cleanup(&self) -> io::Result<()> {
        self.verify_associated_startup()
    }
    /// The managed reconciler charges finite removal dispatch to its shared
    /// scheduling budget. Plain owners keep their existing finite limit.
    fn removal_limits(&mut self, base: Limits) -> io::Result<Limits> {
        Ok(base)
    }
    fn control_paths(&self) -> Vec<PathBuf>;
}
pub(in crate::docker) struct PlainGuardDocker<'a> {
    pub engine: &'a mut PlainEngine,
    pub control: &'a mut Supervisor,
}
impl GuardDocker for PlainGuardDocker<'_> {
    fn origin(&mut self) -> io::Result<EngineOrigin> {
        self.engine.origin(self.control)
    }
    fn query(&mut self, args: &[&str]) -> io::Result<Vec<u8>> {
        self.engine.query(self.control, args)
    }
    fn command(&mut self, args: &[OsString]) -> io::Result<Command> {
        self.engine.command(args)
    }
    fn control_paths(&self) -> Vec<PathBuf> {
        self.engine.control_paths()
    }
}
fn refused() -> io::Error {
    io::Error::other("active guard lifecycle not confirmed")
}
fn require_origin(docker: &mut impl GuardDocker, origin: &EngineOrigin) -> io::Result<()> {
    if docker.origin()? != *origin {
        Err(refused())
    } else {
        Ok(())
    }
}
fn inspect(docker: &mut impl GuardDocker, id: &str) -> io::Result<Value> {
    if !full_id(id) {
        return Err(refused());
    }
    serde_json::from_slice(&docker.query(&[
        "container",
        "inspect",
        "--format",
        "{{json .}}",
        id,
    ])?)
    .map_err(io::Error::other)
}
fn absent(docker: &mut impl GuardDocker, id: &str) -> io::Result<bool> {
    if !full_id(id) {
        return Err(refused());
    }
    let bytes = docker.query(&[
        "container",
        "ls",
        "--all",
        "--no-trunc",
        "--filter",
        &format!("id={id}"),
        "--format",
        "{{.ID}}",
    ])?;
    if bytes.is_empty() {
        Ok(true)
    } else if bytes == format!("{id}\n").as_bytes() {
        Ok(false)
    } else {
        Err(refused())
    }
}
fn no_exec(error: &ProcessError) -> bool {
    matches!(
        error,
        ProcessError::InvalidLimits | ProcessError::Cancelled(_) | ProcessError::Spawn(_)
    )
}
fn successful(report: &Report) -> bool {
    matches!(report.outcome,Outcome::Exited(status) if status.success())
        && report.stdout.is_complete()
        && report.stderr.is_complete()
        && report.input.is_complete()
        && !report.signal_error
        && !report.wait_error
}
fn create_id(report: &Report) -> Option<String> {
    if !successful(report) {
        return None;
    }
    std::str::from_utf8(report.stdout.raw_bytes())
        .ok()?
        .strip_suffix('\n')
        .filter(|id| full_id(id))
        .map(str::to_owned)
}
fn finished(report: &Report) -> bool {
    matches!(report.outcome, Outcome::Exited(_) | Outcome::Stopped { .. })
}

/// One fixed member's live authority and positive evidence. A failed setup
/// retains only cleanup ownership, never a second create or start attempt.
struct Member {
    plan: GuardPlan,
    reserved: Option<ReservedOrdinary>,
    pending: Option<PendingUse>,
    create_attempted: bool,
    create_no_exec: bool,
    create_report: Option<Report>,
    attach_attempted: bool,
    attach_no_exec: bool,
    attach_report: Option<Report>,
    removal_attempted: bool,
}
impl Member {
    fn new(plan: GuardPlan, reserved: ReservedOrdinary) -> Self {
        Self {
            plan,
            reserved: Some(reserved),
            pending: None,
            create_attempted: false,
            create_no_exec: false,
            create_report: None,
            attach_attempted: false,
            attach_no_exec: false,
            attach_report: None,
            removal_attempted: false,
        }
    }
    fn release_reservation(&mut self) {
        if let Some(reserved) = self.reserved.take() {
            self.pending = Some(reserved.retain_for_cleanup());
        }
    }
    fn create(
        &mut self,
        run: &mut GuardRun,
        kind: MemberKind,
        docker: &mut impl GuardDocker,
        worker: &mut Supervisor,
        flight: &mut Option<MemberKind>,
    ) -> io::Result<String> {
        let result = self.create_inner(run, kind, docker, worker, flight);
        if result.is_err() {
            self.release_reservation();
        }
        result
    }
    fn create_inner(
        &mut self,
        run: &mut GuardRun,
        kind: MemberKind,
        docker: &mut impl GuardDocker,
        worker: &mut Supervisor,
        flight: &mut Option<MemberKind>,
    ) -> io::Result<String> {
        if self.create_attempted || worker.is_in_flight() || flight.is_some() {
            return Err(refused());
        }
        self.create_attempted = true;
        self.create_no_exec = true;
        let origin = run.spec().origin.clone();
        let claim = run.member(kind).ok_or_else(refused)?.claim.to_owned();
        let reserved = self.reserved.as_mut().ok_or_else(refused)?;
        if reserved.claim() != claim || !reserved.matches_origin(&origin) {
            return Err(refused());
        }
        #[cfg(test)]
        docker.verify_associated_startup()?;
        run.advance(kind, PlainPhase::CreateOpen)?;
        reserved.begin_create()?;
        let mut command = docker.command(&self.plan.args(&claim)?)?;
        require_origin(docker, &origin)?;
        reserved.verify_sources()?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        self.create_no_exec = false;
        let result = worker.execute(&mut command);
        if worker.is_in_flight() {
            *flight = Some(kind);
            return Err(refused());
        }
        match result {
            Ok(report) if finished(&report) => self.create_report = Some(report),
            Err(error) if no_exec(&error) => {
                self.create_no_exec = true;
                return Err(refused());
            }
            _ => return Err(refused()),
        }
        let id = self
            .create_report
            .as_ref()
            .and_then(create_id)
            .ok_or_else(refused)?;
        require_origin(docker, &origin)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        reserved.record_created(&id)?;
        run.advance(kind, PlainPhase::CreatedClosed(id.clone()))?;
        let observation = inspect(docker, &id)?;
        self.plan.inspect_created(&observation, &id, &claim)?;
        let (configured, effective) = self.plan.mounts.observe(&observation, &[])?;
        require_origin(docker, &origin)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        let reserved = self.reserved.take().ok_or_else(refused)?;
        self.pending = Some(reserved.complete_creation(&configured, &effective)?);
        Ok(id)
    }
    fn authorize_attach(
        &mut self,
        run: &mut GuardRun,
        kind: MemberKind,
        docker: &mut impl GuardDocker,
        id: &str,
    ) -> io::Result<Command> {
        if self.attach_attempted
            || !self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.matches_created_id(id))
        {
            return Err(refused());
        }
        self.attach_attempted = true;
        self.attach_no_exec = true;
        let claim = run.member(kind).ok_or_else(refused)?.claim.to_owned();
        let origin = run.spec().origin.clone();
        let pending = self.pending.as_ref().ok_or_else(refused)?;
        require_origin(docker, &origin)?;
        self.plan
            .inspect_created(&inspect(docker, id)?, id, &claim)?;
        pending.verify_sources()?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        run.advance(kind, PlainPhase::AttachOpen(id.into()))?;
        let command = docker.command(&["start".into(), "-ai".into(), id.into()])?;
        require_origin(docker, &origin)?;
        pending.verify_sources()?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        Ok(command)
    }
    fn publish_create_for_cleanup(
        &mut self,
        run: &mut GuardRun,
        kind: MemberKind,
        docker: &mut impl GuardDocker,
    ) -> io::Result<()> {
        run.retry_uncertain()?;
        let phase = run.member(kind).ok_or_else(refused)?.phase.clone();
        if !matches!(phase, PlainPhase::Prepared | PlainPhase::CreateOpen) {
            return Ok(());
        }
        self.release_reservation();
        if !self.create_attempted || self.create_no_exec {
            return run.advance(kind, PlainPhase::NotSpawned);
        }
        let id = self
            .create_report
            .as_ref()
            .and_then(create_id)
            .ok_or_else(refused)?;
        require_origin(docker, &run.spec().origin)?;
        #[cfg(test)]
        docker.verify_associated_cleanup()?;
        self.pending
            .as_mut()
            .ok_or_else(refused)?
            .record_created(&id)?;
        run.advance(kind, PlainPhase::CreatedClosed(id))
    }
    fn publish_attach_for_cleanup(
        &mut self,
        run: &mut GuardRun,
        kind: MemberKind,
    ) -> io::Result<()> {
        if let PlainPhase::AttachOpen(id) = run.member(kind).ok_or_else(refused)?.phase.clone() {
            if !self.attach_no_exec && !self.attach_report.as_ref().is_some_and(finished) {
                return Err(refused());
            }
            run.advance(kind, PlainPhase::Closed(id))?;
        }
        Ok(())
    }
    fn settle(
        &mut self,
        gate: &TransitionGate,
        run: &mut GuardRun,
        kind: MemberKind,
        docker: &mut impl GuardDocker,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        self.release_reservation();
        settle_member(
            gate,
            run,
            kind,
            docker,
            control,
            &mut self.pending,
            &mut self.removal_attempted,
        )
    }
}

fn settle_member(
    gate: &TransitionGate,
    run: &mut GuardRun,
    kind: MemberKind,
    docker: &mut impl GuardDocker,
    control: &mut Supervisor,
    pending: &mut Option<PendingUse>,
    removal_attempted: &mut bool,
) -> io::Result<()> {
    #[cfg(test)]
    docker.verify_associated_cleanup()?;
    run.verify_gate(gate)?;
    run.retry_uncertain()?;
    if kind == MemberKind::Holder && !run.dependencies_closed() {
        return Err(refused());
    }
    let member = run.member(kind).ok_or_else(refused)?;
    if member.settled {
        return Ok(());
    }
    let origin = run.spec().origin.clone();
    let claim = member.claim.to_owned();
    let name = member.name.to_owned();
    let image = run.spec().image.clone();
    let phase = member.phase.clone();
    if phase == PlainPhase::NotSpawned {
        *pending = None;
        AdmissionTxn::open_active(gate)?
            .settle_no_spawn_claim_for(&claim, &origin)
            .map_err(io::Error::other)?;
        return run.mark_settled(kind);
    }
    if !matches!(
        phase,
        PlainPhase::CreatedClosed(_)
            | PlainPhase::Closed(_)
            | PlainPhase::RemovalOpen(_)
            | PlainPhase::Removed(_)
    ) {
        return Err(refused());
    }
    let id = phase.id().ok_or_else(refused)?.to_owned();
    require_origin(docker, &origin)?;
    if pending.is_none() {
        match AdmissionTxn::open_active(gate)?.recover_claim(&claim, &origin) {
            Ok(owner) => *pending = Some(owner),
            Err(error) => {
                if !matches!(phase, PlainPhase::Removed(_)) || !absent(docker, &id)? {
                    return Err(error);
                }
                #[cfg(test)]
                docker.verify_associated_cleanup()?;
                AdmissionTxn::open_active(gate)?.confirm_settled_claim(&claim, &id)?;
                return run.mark_settled(kind);
            }
        }
    }
    if !pending
        .as_ref()
        .is_some_and(|owner| owner.matches_settlement_id(&claim, &origin, &id))
    {
        return Err(refused());
    }
    if !matches!(phase, PlainPhase::Removed(_)) {
        pending
            .as_ref()
            .ok_or_else(refused)?
            .verify_removal_receipt(&claim, &origin, &id)?;
    }
    if !matches!(phase, PlainPhase::Removed(_)) && !absent(docker, &id)? {
        if *removal_attempted || control.is_in_flight() {
            return Err(refused());
        }
        let pending = pending.as_ref().ok_or_else(refused)?;
        pending.verify_removal_receipt(&claim, &origin, &id)?;
        inspect_closed(docker, &id, &name, &image, &claim)?;
        #[cfg(test)]
        docker.verify_associated_cleanup()?;
        run.advance(kind, PlainPhase::RemovalOpen(id.clone()))?;
        let mut command = docker.command(&["container".into(), "rm".into(), id.clone().into()])?;
        require_origin(docker, &origin)?;
        inspect_closed(docker, &id, &name, &image, &claim)?;
        pending.verify_removal_receipt(&claim, &origin, &id)?;
        let limits = docker.removal_limits(Limits::default())?;
        *control = Supervisor::new(limits, Shutdown::new()).map_err(io::Error::other)?;
        #[cfg(test)]
        docker.verify_associated_cleanup()?;
        // A failed budget or supervisor setup has not dispatched removal.
        *removal_attempted = true;
        let result = control.execute(&mut command);
        if !control.is_in_flight() && result.as_ref().is_err_and(no_exec) {
            *removal_attempted = false;
        }
        if control.is_in_flight() {
            return Err(refused());
        }
    }
    require_origin(docker, &origin)?;
    if !absent(docker, &id)? {
        return Err(refused());
    }
    #[cfg(test)]
    docker.verify_associated_cleanup()?;
    if !matches!(phase, PlainPhase::Removed(_)) {
        run.advance(kind, PlainPhase::Removed(id.clone()))?;
    }
    pending
        .as_mut()
        .ok_or_else(refused)?
        .settle_closed(&origin, |args| {
            let bytes = docker.query(args)?;
            #[cfg(test)]
            docker.verify_associated_cleanup()?;
            Ok(bytes)
        })
        .map_err(io::Error::other)?;
    #[cfg(test)]
    docker.verify_associated_cleanup()?;
    run.mark_settled(kind)?;
    *pending = None;
    Ok(())
}
#[path = "recovery.rs"]
mod recovery;
pub(in crate::docker) use recovery::GuardRecovery;

fn inspect_closed(
    docker: &mut impl GuardDocker,
    id: &str,
    name: &str,
    image: &str,
    claim: &str,
) -> io::Result<Option<i64>> {
    let value = inspect(docker, id)?;
    let state = &value["State"];
    if value["Id"] != id
        || value["Name"] != format!("/{name}")
        || value["Image"] != image
        || value["Config"]["Labels"][CLAIM_LABEL] != claim
        || !matches!(state["Status"].as_str(), Some("created" | "exited"))
        || ["Running", "Paused", "Restarting", "Dead"]
            .iter()
            .any(|key| state[*key] != false)
    {
        return Err(refused());
    }
    Ok(if state["Status"] == "exited" {
        state["ExitCode"]
            .as_i64()
            .filter(|code| (0..=255).contains(code))
    } else {
        None
    })
}

pub(in crate::docker) struct ActiveGuard {
    run: GuardRun,
    holder: Member,
    rules: Option<Member>,
    rules_client: Supervisor,
    protected: Vec<PathBuf>,
    image_volumes: Value,
    allowed_ports: BTreeSet<u16>,
    establish_attempted: bool,
    ready: bool,
    invalidated: bool,
    worker: Supervisor,
    create_flight: Option<MemberKind>,
    holder_client: Supervisor,
    control: Supervisor,
}
impl ActiveGuard {
    pub(in crate::docker) fn prepare_selected(
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
        spec: &GuardSpec,
        owner: GuardOwner,
        shutdown: Shutdown,
        controls: &[PathBuf],
    ) -> io::Result<Self> {
        Self::prepare_selected_on(gate, docker, spec, owner, shutdown, controls, None)
    }
    #[allow(clippy::too_many_arguments)]
    pub(in crate::docker) fn prepare_selected_on(
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
        spec: &GuardSpec,
        owner: GuardOwner,
        shutdown: Shutdown,
        controls: &[PathBuf],
        expected_network: Option<&str>,
    ) -> io::Result<Self> {
        let origin = docker.origin()?;
        let image_name = &spec.image;
        if image_name.is_empty() || image_name.starts_with('-') {
            return Err(refused());
        }
        let image_observation = |docker: &mut dyn GuardDocker,
                                 reference: &str|
         -> io::Result<(ImmutableImageId, Value)> {
            let value: Value = serde_json::from_slice(&docker.query(&[
                "image",
                "inspect",
                "--format",
                "{{json .}}",
                reference,
            ])?)
            .map_err(io::Error::other)?;
            let id = ImmutableImageId::new(value["Id"].as_str().ok_or_else(refused)?)
                .map_err(io::Error::other)?;
            let volumes = value
                .get("Config")
                .and_then(|v| v.get("Volumes"))
                .ok_or_else(refused)?
                .clone();
            Ok((id, volumes))
        };
        let (image, volumes) = image_observation(docker, image_name)?;
        if image_observation(docker, image.as_str())? != (image.clone(), volumes.clone()) {
            return Err(refused());
        }
        let name = GuardPlan::selected_network(spec)?;
        let network_observation = |docker: &mut dyn GuardDocker,
                                   reference: &str|
         -> io::Result<String> {
            let value: Value = serde_json::from_slice(&docker.query(&[
                "network",
                "inspect",
                "--format",
                "{{json .}}",
                reference,
            ])?)
            .map_err(io::Error::other)?;
            if value["Name"] != name || value["Driver"] != "bridge" || value["Scope"] != "local" {
                return Err(refused());
            }
            value["Id"]
                .as_str()
                .filter(|id| full_id(id))
                .map(str::to_owned)
                .ok_or_else(refused)
        };
        let network_id = network_observation(docker, &name)?;
        if expected_network.is_some_and(|id| id != network_id)
            || network_observation(docker, &network_id)? != network_id
        {
            return Err(refused());
        }
        require_origin(docker, &origin)?;
        let guard = Self::prepare(
            gate,
            docker,
            spec,
            &image,
            &network_id,
            &volumes,
            owner,
            shutdown,
            controls,
        )?;
        if guard.run.spec().origin != origin {
            return Err(refused());
        }
        Ok(guard)
    }
    #[allow(clippy::too_many_arguments)]
    pub(in crate::docker) fn prepare(
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
        spec: &GuardSpec,
        image: &ImmutableImageId,
        network_id: &str,
        volumes: &Value,
        owner: GuardOwner,
        shutdown: Shutdown,
        controls: &[PathBuf],
    ) -> io::Result<Self> {
        let plan = GuardPlan::holder(spec, image, network_id, volumes)?;
        let origin = docker.origin()?;
        let mut protected = docker.control_paths();
        protected.extend_from_slice(controls);
        protected.push(std::env::current_exe()?);
        protected.extend(crate::web_search::dynamic_control_paths()?);
        let txn = AdmissionTxn::open_active(gate)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        txn.recover_released_prepared()?;
        let binds = plan.mounts.host_binds().cloned().collect::<Vec<_>>();
        let reserved = txn.reserve_helper_with_controls(&binds, origin.clone(), &protected)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        let run = GuardRun::prepare(
            gate,
            RecordSpec {
                origin,
                image: image.as_str().into(),
                holder_claim: reserved.claim().into(),
                holder_name: plan.name.clone(),
                owner,
            },
        )?;
        let rules_client =
            Supervisor::new(Limits::default(), shutdown.clone()).map_err(io::Error::other)?;
        let worker = Supervisor::new(Limits::default(), shutdown).map_err(io::Error::other)?;
        let holder_client = Supervisor::new(
            Limits {
                runtime: STOP_TIMEOUT,
                ..Limits::default()
            },
            Shutdown::new(),
        )
        .map_err(io::Error::other)?;
        let control =
            Supervisor::new(Limits::default(), Shutdown::new()).map_err(io::Error::other)?;
        Ok(Self {
            run,
            holder: Member::new(plan, reserved),
            rules: None,
            rules_client,
            protected,
            image_volumes: volumes.clone(),
            allowed_ports: spec.allowed_ports.clone(),
            establish_attempted: false,
            ready: false,
            invalidated: false,
            worker,
            create_flight: None,
            holder_client,
            control,
        })
    }
    pub(in crate::docker) fn start_holder(
        &mut self,
        docker: &mut impl GuardDocker,
    ) -> io::Result<()> {
        if self.invalidated {
            return Err(refused());
        }
        let result = self.start_holder_inner(docker);
        if result.is_err() {
            self.invalidate();
        }
        result
    }
    fn start_holder_inner(&mut self, docker: &mut impl GuardDocker) -> io::Result<()> {
        let id = self.holder.create(
            &mut self.run,
            MemberKind::Holder,
            docker,
            &mut self.worker,
            &mut self.create_flight,
        )?;
        let mut command =
            self.holder
                .authorize_attach(&mut self.run, MemberKind::Holder, docker, &id)?;
        self.holder.attach_no_exec = false;
        if let Err(error) = self.holder_client.start_with_held_input(&mut command) {
            self.holder.attach_no_exec = no_exec(&error) && !self.holder_client.is_in_flight();
            return Err(io::Error::other(error));
        }
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if !self.poll_holder() {
                return Err(refused());
            }
            require_origin(docker, &self.run.spec().origin)?;
            let observation = inspect(docker, &id)?;
            if observation["State"]["Status"] == "running" {
                self.holder.plan.inspect_running_holder(
                    &observation,
                    &id,
                    &self.run.spec().holder_claim,
                )?;
                if !self.poll_holder() {
                    return Err(refused());
                }
                return Ok(());
            }
            if observation["State"]["Status"] != "created" || Instant::now() >= deadline {
                return Err(refused());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub(in crate::docker) fn poll_health(&mut self) -> bool {
        self.poll_holder() && !self.invalidated
    }
    /// The parent could not finish preparation. Keep only cleanup authority.
    pub(in crate::docker) fn abandon_start(&mut self) {
        self.invalidate();
        // No new create is allowed after invalidation. Release any admission
        // transaction still held during preparation, retaining only its debt.
        self.holder.release_reservation();
        if let Some(rules) = self.rules.as_mut() {
            rules.release_reservation();
        }
    }
    pub(in crate::docker) fn verify_account(&mut self, gate: &TransitionGate) -> io::Result<()> {
        let result = self.run.verify_gate(gate);
        if result.is_err() {
            self.invalidate();
        }
        result
    }
    fn invalidate(&mut self) {
        self.ready = false;
        self.invalidated = true;
    }
    pub(in crate::docker) fn is_settled(&self) -> bool {
        self.run.is_settled()
    }
    fn poll_holder(&mut self) -> bool {
        self.poll_holder_local().0
    }
    // Healthy held input is intentional ownership, not finite cleanup progress.
    fn poll_holder_local(&mut self) -> (bool, bool) {
        let (healthy, progressing) = match self.holder_client.poll() {
            Poll::Running => {
                let healthy = self.holder_client.healthy_held_input();
                (healthy, !healthy)
            }
            Poll::Finished(report) => {
                self.holder.attach_report = Some(report);
                (false, false)
            }
            _ => (false, false),
        };
        if !healthy {
            self.invalidate();
        }
        (healthy, progressing)
    }
    fn live_holder(&mut self, docker: &mut impl GuardDocker) -> io::Result<String> {
        if self.invalidated {
            return Err(refused());
        }
        let result = self.live_holder_inner(docker);
        if result.is_err() {
            self.invalidate();
        }
        result
    }
    fn live_holder_inner(&mut self, docker: &mut impl GuardDocker) -> io::Result<String> {
        let PlainPhase::AttachOpen(id) = self
            .run
            .member(MemberKind::Holder)
            .ok_or_else(refused)?
            .phase
            .clone()
        else {
            return Err(refused());
        };
        if !self.poll_holder() {
            return Err(refused());
        }
        require_origin(docker, &self.run.spec().origin)?;
        self.holder.plan.inspect_running_holder(
            &inspect(docker, &id)?,
            &id,
            &self.run.spec().holder_claim,
        )?;
        if !self.poll_holder() {
            return Err(refused());
        }
        Ok(id)
    }
    fn holder_exec(
        &mut self,
        docker: &mut impl GuardDocker,
        mode: &str,
        input: Option<Vec<u8>>,
    ) -> io::Result<Vec<u8>> {
        let id = self.live_holder(docker)?;
        let mut command = docker.command(&exec_args(&id, mode))?;
        require_origin(docker, &self.run.spec().origin)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        let report = match input {
            Some(bytes) => self.worker.execute_with_input(&mut command, bytes),
            None => self.worker.execute(&mut command),
        }
        .map_err(io::Error::other)?;
        if self.worker.is_in_flight() || !successful(&report) {
            return Err(refused());
        }
        self.live_holder(docker)?;
        Ok(report.stdout.raw_bytes().to_vec())
    }
    pub(in crate::docker) fn establish(
        &mut self,
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
    ) -> io::Result<()> {
        if self.invalidated {
            return Err(refused());
        }
        let result = self.establish_inner(gate, docker);
        if result.is_err() {
            self.invalidate();
        }
        result
    }
    fn establish_inner(
        &mut self,
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
    ) -> io::Result<()> {
        self.run.verify_gate(gate)?;
        if self.establish_attempted {
            return Err(refused());
        }
        self.establish_attempted = true;
        let facts: Facts = serde_json::from_slice(&self.holder_exec(docker, "discover", None)?)
            .map_err(io::Error::other)?;
        let host = host_addresses()?;
        let blocked = blocked_addresses(&host, &facts);
        if cfg!(target_os = "macos") && facts.names_resolved(HOST_NAME).is_empty() {
            return Err(refused());
        }
        let rules = render(&blocked, &self.allowed_ports, &facts.nameservers());
        self.apply_rules(
            gate,
            docker,
            serde_json::to_vec(&serde_json::json!({"v4":rules.v4,"v6":rules.v6}))
                .map_err(io::Error::other)?,
        )?;
        let canary = Canary::bind(&host)?;
        let mut targets: Vec<(String, u16)> = blocked
            .iter()
            .map(|address| (address.to_string(), canary.port))
            .collect();
        targets.push((HOST_NAME.into(), canary.port));
        let reply: Probe = serde_json::from_slice(
            &self.holder_exec(
                docker,
                "probe",
                Some(
                    serde_json::to_vec(&serde_json::json!({"targets":targets}))
                        .map_err(io::Error::other)?,
                ),
            )?,
        )
        .map_err(io::Error::other)?;
        if !reply.reached.is_empty() || canary.was_reached()? {
            return Err(refused());
        }
        self.live_holder(docker)?;
        self.ready = true;
        Ok(())
    }
    fn apply_rules(
        &mut self,
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
        input: Vec<u8>,
    ) -> io::Result<()> {
        let holder = self.live_holder(docker)?;
        let name = format!("pithos-rules-{}", self.run.spec().holder_claim);
        let plan = GuardPlan::rules(&name, &self.holder.plan.image, &holder, &self.image_volumes)?;
        let origin = self.run.spec().origin.clone();
        let txn = AdmissionTxn::open_active(gate)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        let binds = plan.mounts.host_binds().cloned().collect::<Vec<_>>();
        let reserved = txn.reserve_helper_with_controls(&binds, origin.clone(), &self.protected)?;
        let claim = reserved.claim().to_owned();
        self.rules = Some(Member::new(plan, reserved));
        #[cfg(test)]
        docker.verify_associated_startup()?;
        if let Err(error) = self.run.associate_rules(claim, name) {
            self.rules.as_mut().unwrap().release_reservation();
            return Err(error);
        }
        let rules = self.rules.as_mut().ok_or_else(refused)?;
        let id = rules.create(
            &mut self.run,
            MemberKind::Rules,
            docker,
            &mut self.worker,
            &mut self.create_flight,
        )?;
        let mut command = rules.authorize_attach(&mut self.run, MemberKind::Rules, docker, &id)?;
        // Check the actual held namespace again after the durable attach barrier.
        self.live_holder(docker)?;
        let rules = self.rules.as_mut().ok_or_else(refused)?;
        rules
            .pending
            .as_ref()
            .ok_or_else(refused)?
            .verify_sources()?;
        require_origin(docker, &origin)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        rules.attach_no_exec = false;
        let result = self.rules_client.execute_with_input(&mut command, input);
        if self.rules_client.is_in_flight() {
            return Err(refused());
        }
        match result {
            Ok(report) if finished(&report) => rules.attach_report = Some(report),
            Err(error) if no_exec(&error) => {
                rules.attach_no_exec = true;
            }
            _ => {}
        }
        #[cfg(test)]
        docker.verify_associated_startup()?;
        rules.publish_attach_for_cleanup(&mut self.run, MemberKind::Rules)?;
        require_origin(docker, &origin)?;
        let success = rules.attach_report.as_ref().is_some_and(successful)
            && inspect_closed(
                docker,
                &id,
                &rules.plan.name,
                rules.plan.image.as_str(),
                self.run
                    .member(MemberKind::Rules)
                    .ok_or_else(refused)?
                    .claim,
            )? == Some(0);
        rules.settle(
            gate,
            &mut self.run,
            MemberKind::Rules,
            docker,
            &mut self.control,
        )?;
        if !success {
            return Err(refused());
        }
        self.live_holder(docker)?;
        Ok(())
    }
    pub(in crate::docker) fn ready_holder(
        &mut self,
        docker: &mut impl GuardDocker,
    ) -> io::Result<String> {
        if !self.ready {
            return Err(refused());
        }
        self.live_holder(docker)
    }
    pub(in crate::docker) fn claim(&self) -> &str {
        &self.run.spec().holder_claim
    }
    pub(in crate::docker) fn link_plain(
        &mut self,
        docker: &mut impl GuardDocker,
        plain: &PlainRun,
    ) -> io::Result<String> {
        let id = self.ready_holder(docker)?;
        self.run.link_plain(plain)?;
        self.ready = false;
        self.live_holder(docker)?;
        Ok(format!("container:{id}"))
    }
    pub(in crate::docker) fn verify_plain_open(
        &mut self,
        docker: &mut impl GuardDocker,
        plain: &PlainRun,
    ) -> io::Result<()> {
        if let Err(error) = self.run.verify_plain_open(plain) {
            self.invalidate();
            return Err(error);
        }
        self.live_holder(docker)?;
        Ok(())
    }
    pub(in crate::docker) fn observe_plain_closed(&mut self, plain: &PlainRun) -> io::Result<()> {
        self.run.retry_uncertain()?;
        self.run.observe_plain_closed(plain)
    }
    pub(in crate::docker) fn link_managed(
        &mut self,
        docker: &mut impl GuardDocker,
        manifest: &crate::broker::resources::ResourceManifest,
    ) -> io::Result<String> {
        let id = self.ready_holder(docker)?;
        #[cfg(test)]
        docker.verify_associated_startup()?;
        if let Err(error) = self.run.link_managed(manifest) {
            self.invalidate();
            return Err(error);
        }
        self.ready = false;
        self.live_holder(docker)?;
        Ok(format!("container:{id}"))
    }
    pub(in crate::docker) fn verify_managed_open(
        &mut self,
        docker: &mut impl GuardDocker,
        manifest: &crate::broker::resources::ResourceManifest,
    ) -> io::Result<()> {
        if let Err(error) = self.run.verify_managed_open(manifest) {
            self.invalidate();
            return Err(error);
        }
        self.live_holder(docker)?;
        Ok(())
    }
    #[cfg(test)]
    pub(in crate::docker) fn fixture_holder_reaped(&self) -> bool {
        !self.holder_client.is_in_flight() && self.holder.attach_report.is_some()
    }

    pub(in crate::docker) fn observe_managed_closed(
        &mut self,
        manifest: &crate::broker::resources::ResourceManifest,
    ) -> io::Result<()> {
        self.run.retry_uncertain()?;
        self.run.observe_managed_closed(manifest)
    }
    // Poll local handles without publishing durable closure or sending EOF to
    // the held namespace. A healthy holder must outlive its consumers.
    pub(in crate::docker) fn poll_retained_clients(&mut self) -> io::Result<bool> {
        let worker = self.worker.poll();
        let mut running = matches!(worker, Poll::Running);
        if let Poll::Finished(report) = worker {
            match self.create_flight.take() {
                Some(MemberKind::Holder) => self.holder.create_report = Some(report),
                Some(MemberKind::Rules) => {
                    self.rules.as_mut().ok_or_else(refused)?.create_report = Some(report)
                }
                None => {}
            }
        }
        let rules = self.rules_client.poll();
        running |= matches!(rules, Poll::Running);
        if let Poll::Finished(report) = rules {
            self.rules.as_mut().ok_or_else(refused)?.attach_report = Some(report);
        }
        running |= matches!(self.control.poll(), Poll::Running);
        if self.holder_client.is_in_flight() {
            running |= self.poll_holder_local().1;
        }
        Ok(running)
    }

    pub(in crate::docker) fn cleanup(
        &mut self,
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
    ) -> io::Result<()> {
        self.invalidate();
        self.poll_retained_clients()?;
        #[cfg(test)]
        docker.verify_associated_cleanup()?;
        self.run.verify_gate(gate)?;
        self.run.retry_uncertain()?;
        if self.worker.is_in_flight()
            || self.rules_client.is_in_flight()
            || self.control.is_in_flight()
        {
            return Err(refused());
        }
        if let Some(rules) = self.rules.as_mut() {
            // The association can fail before Store records an uncertain
            // replacement. Retain its exact prospective claim and publish
            // only cleanup evidence when the original storage is available.
            if self.run.member(MemberKind::Rules).is_none() {
                if rules.create_attempted {
                    return Err(refused());
                }
                rules.release_reservation();
                let claim = rules
                    .pending
                    .as_ref()
                    .ok_or_else(refused)?
                    .claim()
                    .to_owned();
                self.run.associate_rules(claim, rules.plan.name.clone())?;
            }
            rules.publish_create_for_cleanup(&mut self.run, MemberKind::Rules, docker)?;
            #[cfg(test)]
            docker.verify_associated_cleanup()?;
            rules.publish_attach_for_cleanup(&mut self.run, MemberKind::Rules)?;
            rules.settle(
                gate,
                &mut self.run,
                MemberKind::Rules,
                docker,
                &mut self.control,
            )?;
        }
        if !self.run.dependencies_closed() {
            return Err(refused());
        }
        self.holder
            .publish_create_for_cleanup(&mut self.run, MemberKind::Holder, docker)?;
        #[cfg(test)]
        docker.verify_associated_cleanup()?;
        if self.holder_client.is_in_flight() {
            let _ = self.holder_client.close_held_input();
            let deadline = Instant::now() + STOP_TIMEOUT + Duration::from_secs(2);
            while self.holder_client.is_in_flight() {
                let _ = self.poll_holder();
                if self.holder_client.is_in_flight() && Instant::now() >= deadline {
                    return Err(refused());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        #[cfg(test)]
        docker.verify_associated_cleanup()?;
        self.holder
            .publish_attach_for_cleanup(&mut self.run, MemberKind::Holder)?;
        self.holder.settle(
            gate,
            &mut self.run,
            MemberKind::Holder,
            docker,
            &mut self.control,
        )
    }
}

#[cfg(test)]
pub(in crate::docker) mod tests {
    use super::*;
    use serde_json::json;
    use std::{collections::BTreeSet, fs, path::Path};
    pub(in crate::docker) struct Fixture {
        root: PathBuf,
        account: PathBuf,
        holder_id: String,
        daemon: String,
        pub engine: EngineOrigin,
        pub image: ImmutableImageId,
    }
    impl Fixture {
        fn new(root: &Path) -> Self {
            Self::with_holder(
                root,
                &root.join("account"),
                "d".repeat(64),
                "guard-fixture",
                EngineOrigin::new([3; 32], "guard-fixture".into()).unwrap(),
                ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap(),
            )
        }
        pub(in crate::docker) fn with_holder(
            root: &Path,
            account: &Path,
            holder_id: String,
            daemon: &str,
            engine: EngineOrigin,
            image: ImmutableImageId,
        ) -> Self {
            fs::write(root.join("docker.py"),r#"
import sys,json,pathlib
root=pathlib.Path(sys.argv[1]); account=pathlib.Path(sys.argv[2]); cid=sys.argv[3];args=sys.argv[4:];rid='e'*64
registry=account/'.pithos-worktree-admission-v1'
if args[0]=='create':
    claim=next(a.split('=',1)[1] for a in args if a.startswith('io.pithos.guard.claim='))
    receipt=registry/'registry'/'uses'/'receipts'/claim
    assert receipt.read_bytes()==b'creating-v1\n'
    if 'apply'==args[-1]:
        assert (root/'started').exists() and not (root/'exited').exists() and (root/'discovered').exists()
        owner=(root/'create-id').read_text();state=json.loads((registry/'guards'/owner/'state').read_text());assert state['rules']['claim']==claim and state['rules']['state']['phase']['phase']=='create_open'
        assert not (root/'rules-id').exists();(root/'rules-id').write_text(claim);(root/'rules-name').write_text(args[args.index('--name')+1]);print(rid)
    else:
        state=json.loads((registry/'guards'/claim/'state').read_text());assert state['holder']['phase']['phase']=='create_open'
        assert not (root/'create-id').exists();(root/'create-id').write_text(claim);print(cid)
if args==['exec','-i',cid,'/usr/bin/python3','-I','-c',args[-2],'discover']:
    assert not (root/'exited').exists(); (root/'discovered').touch(); print(json.dumps({'names':{'host.docker.internal':['192.0.2.1']},'nameservers':[],'gateways':[]}))
if args==['start','-ai',rid]:
    owner=(root/'create-id').read_text();state=json.loads((registry/'guards'/owner/'state').read_text());assert state['rules']['state']['phase']=={'phase':'attach_open','id':rid}
    assert (root/'inspected-rules').exists();assert not (root/'exited').exists();assert set(json.load(sys.stdin))=={'v4','v6'}; (root/'rules-exited').touch()
if args==['container','rm',rid]:
    owner=(root/'create-id').read_text();state=json.loads((registry/'guards'/owner/'state').read_text());assert state['rules']['state']['phase']=={'phase':'removal_open','id':rid} and (root/'rules-exited').exists();assert not (root/'exited').exists();(root/'rules-removed').touch()
if args==['exec','-i',cid,'/usr/bin/python3','-I','-c',args[-2],'probe']:
    assert (root/'rules-removed').exists() and not (root/'exited').exists();assert json.load(sys.stdin)['targets'];(root/'probed').touch();print(json.dumps({'reached':[]}))
if args==['start','-ai',cid]:
    claim=(root/'create-id').read_text();state=json.loads((registry/'guards'/claim/'state').read_text())
    assert state['holder']['phase']=={'phase':'attach_open','id':cid}
    assert (registry/'registry'/'uses'/'receipts'/claim).read_text()==cid
    assert (root/'inspected-created').exists()
    assert not (root/'started').exists();(root/'started').touch()
    assert sys.stdin.buffer.read()==b''
    (root/'exited').touch()
if args==['container','rm',cid]:
    claim=(root/'create-id').read_text();state=json.loads((registry/'guards'/claim/'state').read_text());assert state['holder']['phase']=={'phase':'removal_open','id':cid} and (not (root/'started').exists() or (root/'exited').exists())
    with (root/'rm-invocations').open('a') as log: log.write('rm\n')
    if not (root/'rm-noeffect').exists(): (root/'removed').touch()
"#).unwrap();
            Self {
                root: root.into(),
                account: account.into(),
                holder_id,
                daemon: daemon.into(),
                engine,
                image,
            }
        }
        pub(in crate::docker) fn inspection(&self) -> Value {
            let claim = fs::read_to_string(self.root.join("create-id")).unwrap();
            let running = self.root.join("started").exists() && !self.root.join("exited").exists();
            let status = if running {
                "running"
            } else if self.root.join("exited").exists() {
                "exited"
            } else {
                "created"
            };
            json!({"Id":self.holder_id,"Name":"/pithos-holder","Image":self.image.as_str(),"Path":"/bin/cat","Args":[],"Config":{"Image":self.image.as_str(),"User":"501:20","Entrypoint":["/bin/cat"],"Cmd":null,"Labels":{"io.pithos.guard.claim":claim},"Volumes":null,"Tty":false,"OpenStdin":true,"StdinOnce":true,"AttachStdin":true,"AttachStdout":true,"AttachStderr":true,"Hostname":"pithos-demo"},"HostConfig":{"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"AutoRemove":false,"ReadonlyRootfs":true,"Privileged":false,"CapDrop":["ALL"],"CapAdd":null,"SecurityOpt":["no-new-privileges"],"PublishAllPorts":false,"PidMode":"","IpcMode":"private","UsernsMode":"","Memory":67108864,"PidsLimit":32,"NetworkMode":"bridge","ExtraHosts":null,"Tmpfs":null,"Mounts":null},"Mounts":[],"NetworkSettings":{"Networks":{"bridge":{"NetworkID":if running{"c".repeat(64)}else{String::new()},"Aliases":null}}},"State":{"Status":status,"Running":running,"Paused":false,"Restarting":false,"Dead":false,"OOMKilled":false,"Error":"","ExitCode":0}})
        }
    }
    impl GuardDocker for Fixture {
        fn origin(&mut self) -> io::Result<EngineOrigin> {
            Ok(self.engine.clone())
        }
        fn command(&mut self, args: &[OsString]) -> io::Result<Command> {
            if args.first().is_some_and(|arg| arg == "container")
                && args.get(1).is_some_and(|arg| arg == "rm")
                && self.root.join("spawn-fail-rm").exists()
            {
                return Ok(Command::new(self.root.join("nonexistent-client")));
            }
            let mut command = Command::new("/usr/bin/python3");
            command
                .arg(self.root.join("docker.py"))
                .arg(&self.root)
                .arg(&self.account)
                .arg(&self.holder_id)
                .args(args);
            Ok(command)
        }
        fn query(&mut self, args: &[&str]) -> io::Result<Vec<u8>> {
            if args.len() == 5 && args[..4] == ["image", "inspect", "--format", "{{json .}}"] {
                assert!(args[4] == "fixture-image" || args[4] == self.image.as_str());
                return Ok(serde_json::to_vec(
                    &json!({"Id":self.image.as_str(),"Config":{"Volumes":if self.root.join("image-volume").exists(){json!({"/fixture":{}})}else{Value::Null}}}),
                )?);
            }
            if args == ["network", "inspect", "--format", "{{json .}}", "bridge"]
                || args
                    == [
                        "network",
                        "inspect",
                        "--format",
                        "{{json .}}",
                        &"c".repeat(64),
                    ]
            {
                return Ok(serde_json::to_vec(
                    &json!({"Name":"bridge","Id":"c".repeat(64),"Driver":"bridge","Scope":"local"}),
                )?);
            }
            if args == ["info", "--format", "{{.ID}}"] {
                return Ok(format!("{}\n", self.daemon).into_bytes());
            }
            if args
                == [
                    "container",
                    "ls",
                    "--all",
                    "--no-trunc",
                    "--filter",
                    &format!("id={}", "e".repeat(64)),
                    "--format",
                    "{{.ID}}",
                ]
            {
                return Ok(
                    if self.root.join("rules-removed").exists()
                        || !self.root.join("rules-id").exists()
                    {
                        vec![]
                    } else {
                        format!("{}\n", "e".repeat(64)).into_bytes()
                    },
                );
            }
            if args
                == [
                    "container",
                    "inspect",
                    "--format",
                    "{{json .}}",
                    &"e".repeat(64),
                ]
            {
                let mut result = self.inspection();
                let claim = fs::read_to_string(self.root.join("rules-id"))?;
                let name = fs::read_to_string(self.root.join("rules-name"))?;
                result["Id"] = json!("e".repeat(64));
                result["Name"] = json!(format!("/{name}"));
                result["Config"]["Labels"][CLAIM_LABEL] = json!(claim);
                result["Config"]["User"] = json!("0:0");
                result["Config"]["Entrypoint"] = json!(["/usr/bin/python3"]);
                result["Path"] = json!("/usr/bin/python3");
                result["Args"] = json!(["-I", "-c", super::super::SCRIPT, "apply"]);
                result["Config"]["Cmd"] = result["Args"].clone();
                result["HostConfig"]["Memory"] = json!(0);
                result["HostConfig"]["PidsLimit"] = json!(0);
                result["HostConfig"]["NetworkMode"] =
                    json!(format!("container:{}", self.holder_id));
                result["HostConfig"]["CapAdd"] = json!(["NET_ADMIN"]);
                result["HostConfig"]["Tmpfs"] = json!({"/run":""});
                result["NetworkSettings"]["Networks"] = json!({});
                result["State"]["Running"] = json!(false);
                result["State"]["Status"] = json!(if self.root.join("rules-exited").exists() {
                    "exited"
                } else {
                    "created"
                });
                fs::write(self.root.join("inspected-rules"), b"")?;
                return Ok(serde_json::to_vec(&result)?);
            }
            if args
                == [
                    "container",
                    "ls",
                    "--all",
                    "--no-trunc",
                    "--filter",
                    &format!("id={}", self.holder_id),
                    "--format",
                    "{{.ID}}",
                ]
            {
                return Ok(if self.root.join("removed").exists() {
                    vec![]
                } else {
                    format!("{}\n", self.holder_id).into_bytes()
                });
            }
            assert_eq!(
                args,
                [
                    "container",
                    "inspect",
                    "--format",
                    "{{json .}}",
                    &self.holder_id
                ]
            );
            let observed = self.inspection();
            if observed["State"]["Status"] == "created" {
                fs::write(self.root.join("inspected-created"), b"")?;
            }
            let mut observed = observed;
            if self.root.join("bad-inventory").exists() {
                observed["HostConfig"]["Binds"] = json!(["unexpected-fixture-bind"]);
            }
            Ok(serde_json::to_vec(&observed)?)
        }
        fn control_paths(&self) -> Vec<PathBuf> {
            vec![self.root.join("docker.py")]
        }
    }
    fn active_fixture(root: &Path) -> (TransitionGate, Fixture, GuardSpec) {
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let docker = Fixture::new(root);
        let spec = GuardSpec {
            name: "pithos-holder".into(),
            image: "fixture-image".into(),
            network_options: vec![
                "--network=bridge".into(),
                "--hostname".into(),
                "pithos-demo".into(),
            ],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        (gate, docker, spec)
    }
    fn prepare_fixture(
        gate: &TransitionGate,
        docker: &mut Fixture,
        spec: &GuardSpec,
    ) -> ActiveGuard {
        let image = docker.image.clone();
        ActiveGuard::prepare(
            gate,
            docker,
            spec,
            &image,
            &"c".repeat(64),
            &json!(null),
            GuardOwner::Plain,
            Shutdown::new(),
            &[],
        )
        .unwrap()
    }
    #[test]
    fn managed_guard_pair_requires_exact_manifest_parent_before_start_or_cleanup() {
        use crate::broker::{
            journal::State,
            resources::{GuardParentKind, PiGuardDebt, ProbeSpec, Resource, ResourceManifest},
        };
        use std::os::unix::fs::PermissionsExt;
        for kind in [
            GuardParentKind::Pi,
            GuardParentKind::Browser,
            GuardParentKind::Postgres,
            GuardParentKind::App,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let (gate, mut docker, spec) = active_fixture(&root);
            let directory = root.join("manifest");
            fs::create_dir(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let mut manifest = ResourceManifest::open(&directory, "run-1").unwrap();
            let mut guard = ActiveGuard::prepare_selected(
                &gate,
                &mut docker,
                &spec,
                GuardOwner::Managed {
                    directory: directory.clone(),
                    run: "run-1".into(),
                },
                Shutdown::new(),
                &[],
            )
            .unwrap();
            let debt = PiGuardDebt {
                holder_claim: guard.claim().into(),
                request: "pi".into(),
                name: format!("pithos-probe-{}", "a".repeat(32)),
                selection: "03".repeat(32),
                daemon_id: "guard-fixture".into(),
                settled: false,
            };
            manifest.reserve_guard(kind, debt.clone(), None).unwrap();
            assert!(!manifest.is_settled());
            guard.start_holder(&mut docker).unwrap();
            guard.establish(&gate, &mut docker).unwrap();
            let operation = match kind {
                GuardParentKind::Browser => {
                    json!({"kind":"browser","network":format!("pithos-probe-{}","c".repeat(32)),"viewer":false,"server_source":"/server.json","holder":"d".repeat(64),"guard_claim":debt.holder_claim})
                }
                GuardParentKind::Pi => {
                    json!({"kind":"pi","home_volume":"pi-home","workspace":"/workspace","credential_source":"/credential","host_access":"offline","holder":"d".repeat(64),"mount_claim":"f".repeat(64),"guard_claim":debt.holder_claim})
                }
                GuardParentKind::Postgres => {
                    json!({"kind":"postgres","network":format!("pithos-probe-{}","c".repeat(32)),"database":"fixture","volumes":["/var/lib/postgresql/data"],"env_source":"/private/postgres.env","holder":"d".repeat(64),"guard_claim":debt.holder_claim})
                }
                GuardParentKind::App => {
                    json!({"kind":"app","network":format!("pithos-probe-{}","c".repeat(32)),"logical":"api","host":crate::broker::app::app_host("run-1","api"),"holder":"d".repeat(64),"guard_claim":debt.holder_claim})
                }
            };
            let spec = ProbeSpec {
                image: docker.image.as_str().into(),
                uid: 501,
                gid: 20,
                operation: serde_json::from_value(operation).unwrap(),
                program_digest: "b".repeat(64),
            };
            let mut r = Resource {
                request_id: debt.request.clone(),
                digest: spec.digest().unwrap(),
                selection: debt.selection.clone(),
                daemon_id: debt.daemon_id.clone(),
                name: debt.name.clone(),
                labels: Resource::labels("run-1", &debt.request, &debt.name),
                image: spec.image.clone(),
                spec,
                helper_mount_claim: (kind != GuardParentKind::Pi).then(|| "f".repeat(64)),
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
            manifest.begin(r.clone()).unwrap();
            guard.link_managed(&mut docker, &manifest).unwrap();
            guard.verify_managed_open(&mut docker, &manifest).unwrap();
            assert!(guard.observe_managed_closed(&manifest).is_err());
            assert!(guard.cleanup(&gate, &mut docker).is_err());
            assert!(!root.join("exited").exists());
            r.not_spawned = true;
            r.local_reaped = true;
            r.removed = true;
            manifest.update(r.clone()).unwrap();
            assert!(guard.observe_managed_closed(&manifest).is_err());
            r.mount_settled = true;
            manifest.update(r.clone()).unwrap();
            guard.observe_managed_closed(&manifest).unwrap();
            guard.cleanup(&gate, &mut docker).unwrap();
            assert!(!manifest.is_settled());
            manifest.settle_guard(kind, &debt).unwrap();
            manifest.finish(&debt.request, State::Failed).unwrap();
            assert!(manifest.is_settled());
        }
    }
    #[test]
    fn guard_selected_preparation_confirms_immutable_image_and_network() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (gate, mut docker, spec) = active_fixture(&root);
        fs::write(root.join("image-volume"), b"").unwrap();
        assert!(
            ActiveGuard::prepare_selected(
                &gate,
                &mut docker,
                &spec,
                GuardOwner::Plain,
                Shutdown::new(),
                &[]
            )
            .is_err()
        );
        assert!(!root.join("create-id").exists());
        fs::remove_file(root.join("image-volume")).unwrap();
        assert!(
            ActiveGuard::prepare_selected_on(
                &gate,
                &mut docker,
                &spec,
                GuardOwner::Plain,
                Shutdown::new(),
                &[],
                Some(&"b".repeat(64))
            )
            .is_err(),
            "a different recorded network ID cannot authorize this guard"
        );
        let mut guard = ActiveGuard::prepare_selected(
            &gate,
            &mut docker,
            &spec,
            GuardOwner::Plain,
            Shutdown::new(),
            &[],
        )
        .unwrap();
        guard.start_holder(&mut docker).unwrap();
        guard.establish(&gate, &mut docker).unwrap();
        guard.cleanup(&gate, &mut docker).unwrap();
        assert!(guard.is_settled());
    }
    #[test]
    fn guard_live_removal_can_retry_positive_spawn_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (gate, mut docker, spec) = active_fixture(&root);
        let mut guard = prepare_fixture(&gate, &mut docker, &spec);
        guard.start_holder(&mut docker).unwrap();
        fs::write(root.join("spawn-fail-rm"), b"").unwrap();
        assert!(guard.cleanup(&gate, &mut docker).is_err());
        assert!(!root.join("rm-invocations").exists());
        assert!(matches!(
            guard.run.member(MemberKind::Holder).unwrap().phase,
            PlainPhase::RemovalOpen(_)
        ));
        fs::remove_file(root.join("spawn-fail-rm")).unwrap();
        guard.cleanup(&gate, &mut docker).unwrap();
        assert_eq!(fs::read(root.join("rm-invocations")).unwrap(), b"rm\n");
        assert!(guard.run.is_settled());
    }
    #[test]
    fn guard_reconciles_an_unpublished_rules_association_without_spawn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (gate, mut docker, spec) = active_fixture(&root);
        let mut guard = prepare_fixture(&gate, &mut docker, &spec);
        guard.start_holder(&mut docker).unwrap();
        crate::worktree_trust::guard_run::fail_next_rules_association();
        assert!(guard.establish(&gate, &mut docker).is_err());
        assert!(guard.rules.is_some());
        assert!(guard.run.member(MemberKind::Rules).is_none());
        assert!(!root.join("rules-id").exists());
        guard.cleanup(&gate, &mut docker).unwrap();
        let rules = guard.run.member(MemberKind::Rules).unwrap();
        assert_eq!(rules.phase, &PlainPhase::NotSpawned);
        assert!(rules.settled && guard.run.is_settled());
        assert!(!root.join("rules-id").exists());
    }
    #[test]
    fn guard_readiness_is_invalidated_by_a_failed_holder_observation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (gate, mut docker, spec) = active_fixture(&root);
        let mut guard = prepare_fixture(&gate, &mut docker, &spec);
        guard.start_holder(&mut docker).unwrap();
        guard.establish(&gate, &mut docker).unwrap();
        assert_eq!(guard.ready_holder(&mut docker).unwrap(), "d".repeat(64));
        fs::write(root.join("bad-inventory"), b"").unwrap();
        assert!(guard.ready_holder(&mut docker).is_err());
        fs::remove_file(root.join("bad-inventory")).unwrap();
        let stale = guard.ready_holder(&mut docker);
        guard.cleanup(&gate, &mut docker).unwrap();
        assert!(stale.is_err());
    }
    #[test]
    fn guard_reopened_cleanup_never_replays_removal_or_attachment() {
        for removal_open in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let account = root.join("account");
            fs::create_dir(&account).unwrap();
            let gate = TransitionGate::active_fixture(&account).unwrap();
            let mut docker = Fixture::new(&root);
            let spec = GuardSpec {
                name: "pithos-holder".into(),
                image: "fixture-image".into(),
                network_options: vec![
                    "--network=bridge".into(),
                    "--hostname".into(),
                    "pithos-demo".into(),
                ],
                labels: vec![],
                allowed_ports: BTreeSet::new(),
            };
            let image = docker.image.clone();
            let mut guard = ActiveGuard::prepare(
                &gate,
                &mut docker,
                &spec,
                &image,
                &"c".repeat(64),
                &json!(null),
                GuardOwner::Plain,
                Shutdown::new(),
                &[],
            )
            .unwrap();
            let claim = guard.run.spec().holder_claim.clone();
            fs::write(root.join("bad-inventory"), b"").unwrap();
            assert!(guard.start_holder(&mut docker).is_err());
            assert_eq!(
                guard.run.member(MemberKind::Holder).unwrap().phase,
                &PlainPhase::CreatedClosed("d".repeat(64))
            );
            assert!(!root.join("started").exists());
            if removal_open {
                fs::write(root.join("rm-noeffect"), b"").unwrap();
                assert!(guard.cleanup(&gate, &mut docker).is_err());
                assert!(matches!(
                    guard.run.member(MemberKind::Holder).unwrap().phase,
                    PlainPhase::RemovalOpen(_)
                ));
            }
            drop(guard);
            let mut recovery = GuardRecovery::reopen(&gate, &claim).unwrap();
            if removal_open {
                assert!(recovery.cleanup(&gate, &mut docker).is_err());
                assert_eq!(fs::read(root.join("rm-invocations")).unwrap(), b"rm\n");
                fs::write(root.join("removed"), b"").unwrap();
            }
            recovery.cleanup(&gate, &mut docker).unwrap();
            assert_eq!(fs::read(root.join("rm-invocations")).unwrap(), b"rm\n");
            assert!(!root.join("started").exists());
            assert!(recovery.is_settled());
        }
    }
    #[test]
    fn guard_settlement_requires_receipt_to_match_the_recorded_member_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let mut docker = Fixture::new(&root);
        let spec = GuardSpec {
            name: "pithos-holder".into(),
            image: "fixture-image".into(),
            network_options: vec![
                "--network=bridge".into(),
                "--hostname".into(),
                "pithos-demo".into(),
            ],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        let image = docker.image.clone();
        let mut guard = ActiveGuard::prepare(
            &gate,
            &mut docker,
            &spec,
            &image,
            &"c".repeat(64),
            &json!(null),
            GuardOwner::Plain,
            Shutdown::new(),
            &[],
        )
        .unwrap();
        guard.start_holder(&mut docker).unwrap();
        guard.holder_client.close_held_input().unwrap();
        while guard.holder_client.is_in_flight() {
            guard.poll_holder();
            std::thread::sleep(Duration::from_millis(5));
        }
        guard
            .holder
            .publish_attach_for_cleanup(&mut guard.run, MemberKind::Holder)
            .unwrap();
        let claim = guard.run.spec().holder_claim.clone();
        let registry = account.join(".pithos-worktree-admission-v1/registry/uses");
        // Simulate a released handle and contradictory persisted fixture data.
        guard.holder.pending = None;
        fs::write(registry.join("receipts").join(&claim), "e".repeat(64)).unwrap();
        fs::write(root.join("removed"), b"").unwrap();
        let result = guard.cleanup(&gate, &mut docker);
        assert!(result.is_err());
        assert_eq!(
            guard.run.member(MemberKind::Holder).unwrap().phase,
            &PlainPhase::Closed("d".repeat(64))
        );
        assert!(registry.join(claim).exists());
    }
    #[test]
    fn active_guard_requires_completed_rules_and_canary_before_linking_consumer() {
        use crate::worktree_trust::plain_run::PlainRunSpec;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let mut docker = Fixture::new(&root);
        let spec = GuardSpec {
            name: "pithos-holder".into(),
            image: "fixture-image".into(),
            network_options: vec![
                "--network=bridge".into(),
                "--hostname".into(),
                "pithos-demo".into(),
            ],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        let image = docker.image.clone();
        let mut guard = ActiveGuard::prepare(
            &gate,
            &mut docker,
            &spec,
            &image,
            &"c".repeat(64),
            &json!(null),
            GuardOwner::Plain,
            Shutdown::new(),
            &[],
        )
        .unwrap();
        guard.start_holder(&mut docker).unwrap();
        let spec = PlainRunSpec {
            claim: "f".repeat(64),
            origin: docker.engine.clone(),
            image: docker.image.as_str().into(),
            home: "pithos-home-demo".into(),
            holder: "d".repeat(64),
            guard_claim: Some(guard.claim().into()),
            name: "pithos-demo-42".into(),
            home_root: gate.active_home_root().unwrap(),
        };
        let mut plain = PlainRun::prepare(&gate, spec.clone()).unwrap();
        assert!(guard.link_plain(&mut docker, &plain).is_err());
        guard.establish(&gate, &mut docker).unwrap();
        assert!(root.join("probed").exists() && root.join("rules-removed").exists());
        let mut other = spec.clone();
        other.claim = "9".repeat(64);
        other.holder = "8".repeat(64);
        let wrong = PlainRun::prepare(&gate, other).unwrap();
        assert!(guard.link_plain(&mut docker, &wrong).is_err());
        assert_eq!(
            guard.link_plain(&mut docker, &plain).unwrap(),
            format!("container:{}", "d".repeat(64))
        );
        guard.verify_plain_open(&mut docker, &plain).unwrap();
        fs::write(root.join("bad-inventory"), b"").unwrap();
        assert!(guard.verify_plain_open(&mut docker, &plain).is_err());
        fs::remove_file(root.join("bad-inventory")).unwrap();
        assert!(
            guard.verify_plain_open(&mut docker, &plain).is_err(),
            "a linked consumer cannot regain an invalidated holder proof"
        );
        assert!(guard.cleanup(&gate, &mut docker).is_err());
        assert!(!root.join("exited").exists());
        assert!(guard.observe_plain_closed(&plain).is_err());
        // Fixture supplies positive no-exec and mount settlement. The guard
        // checks the exact durable parent association before closing stdin.
        plain.advance(PlainPhase::NotSpawned).unwrap();
        assert!(guard.observe_plain_closed(&plain).is_err());
        plain.mark_mount_settled().unwrap();
        guard.observe_plain_closed(&plain).unwrap();
        guard.cleanup(&gate, &mut docker).unwrap();
        assert!(guard.run.is_settled());
        assert!(root.join("removed").exists());
    }
    #[test]
    fn active_guard_holder_creates_inspects_and_holds_exact_attached_client() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let mut docker = Fixture::new(&root);
        let spec = GuardSpec {
            name: "pithos-holder".into(),
            image: "fixture-image".into(),
            network_options: vec![
                "--network=bridge".into(),
                "--hostname".into(),
                "pithos-demo".into(),
            ],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        let image = docker.image.clone();
        let mut guard = ActiveGuard::prepare(
            &gate,
            &mut docker,
            &spec,
            &image,
            &"c".repeat(64),
            &json!(null),
            GuardOwner::Plain,
            Shutdown::new(),
            &[],
        )
        .unwrap();
        guard.start_holder(&mut docker).unwrap();
        let live = root.join("started").exists() && !root.join("exited").exists();
        let repeated = guard.start_holder(&mut docker);
        guard.cleanup(&gate, &mut docker).unwrap();
        assert!(live && repeated.is_err());
        assert!(root.join("removed").exists());
        assert_eq!(fs::read(root.join("rm-invocations")).unwrap(), b"rm\n");
    }
}
