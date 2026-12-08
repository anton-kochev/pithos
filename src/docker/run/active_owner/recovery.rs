//! Cleanup-only owner for released plain final consumers. No launch authority.
use super::*;

pub(super) struct PlainRecovery<'a> {
    gate: &'a TransitionGate,
    run: PlainRun,
    pending: Option<PendingUse>,
    guard: Option<crate::docker::host_guard::active_owner::GuardRecovery>,
    removal_attempted: bool,
}

impl<'a> PlainRecovery<'a> {
    pub(super) fn reopen(gate: &'a TransitionGate, claim: &str) -> io::Result<Self> {
        let run = PlainRun::reopen(gate, claim)?;
        let removal_attempted = matches!(
            run.phase(),
            PlainPhase::RemovalOpen(_) | PlainPhase::Removed(_)
        );
        Ok(Self {
            gate,
            run,
            pending: None,
            guard: None,
            removal_attempted,
        })
    }

    fn origin(
        &self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
    ) -> io::Result<EngineOrigin> {
        let observed = engine.origin(control)?;
        if observed != self.run.spec().origin {
            return Err(refused());
        }
        Ok(observed)
    }

    pub(super) fn recover_mounts(
        &mut self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        self.run.retry_uncertain()?;
        if self.run.mounts_settled() {
            return Ok(());
        }
        let claim = self.run.spec().claim.clone();
        match self.run.phase() {
            PlainPhase::Prepared => self.run.recover_no_spawn(self.gate)?,
            PlainPhase::CreateOpen => {
                if self.run.recover_no_spawn(self.gate).is_err() {
                    let origin = self.origin(engine, control)?;
                    if self.pending.is_none() {
                        self.pending = Some(
                            AdmissionTxn::open_active(self.gate)?.recover_claim(&claim, &origin)?,
                        );
                    }
                    self.run
                        .recover_created_closed(self.pending.as_ref().ok_or_else(refused)?)?;
                }
            }
            PlainPhase::AttachOpen(_) => return Err(refused()),
            _ => {}
        }
        if self.run.phase() == &PlainPhase::NotSpawned {
            AdmissionTxn::open_active(self.gate)?
                .settle_no_spawn_claim_for(&claim, &self.run.spec().origin)
                .map_err(io::Error::other)?;
            return self.run.mark_mount_settled();
        }
        let id = match self.run.phase() {
            PlainPhase::CreatedClosed(id)
            | PlainPhase::Closed(id)
            | PlainPhase::RemovalOpen(id)
            | PlainPhase::Removed(id) => id.clone(),
            _ => return Err(refused()),
        };
        let origin = self.origin(engine, control)?;
        if self.pending.is_none() {
            match AdmissionTxn::open_active(self.gate)?.recover_claim(&claim, &origin) {
                Ok(pending) => self.pending = Some(pending),
                Err(error) => {
                    // A durable Removed record permits re-confirming an
                    // already-deleted intent, but never assumes that an
                    // unreadable or missing claim proves container removal.
                    if !matches!(self.run.phase(), PlainPhase::Removed(_))
                        || !engine.id_absent(control, &id)?
                    {
                        return Err(error);
                    }
                    AdmissionTxn::open_active(self.gate)?.confirm_settled_claim(&claim, &id)?;
                    return self.run.mark_mount_settled();
                }
            }
        }
        if self.pending.as_ref().and_then(PendingUse::recovered_id) != Some(id.as_str()) {
            return Err(refused());
        }
        remove_exact_closed(
            &mut self.run,
            &mut self.removal_attempted,
            self.pending.as_ref(),
            engine,
            control,
            &origin,
        )?;
        self.pending
            .as_mut()
            .ok_or_else(refused)?
            .settle_closed(&origin, |args| engine.query(control, args))
            .map_err(io::Error::other)?;
        self.run.mark_mount_settled()
    }

    pub(super) fn finish_guard_after_consumer(
        &mut self,
        engine: &mut PlainEngine,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        self.run.retry_uncertain()?;
        if !self.run.mounts_settled() {
            return Err(refused());
        }
        if let Some(claim) = self.run.spec().guard_claim.as_deref() {
            if self.guard.is_none() {
                self.guard = Some(
                    crate::docker::host_guard::active_owner::GuardRecovery::reopen(
                        self.gate, claim,
                    )?,
                );
            }
            let guard = self.guard.as_mut().ok_or_else(refused)?;
            guard.observe_plain_closed(&self.run)?;
            guard.cleanup(self.gate, &mut PlainGuardDocker { engine, control })?;
        }
        Ok(())
    }
    /// Call only after positive closure of every associated helper home consumer.
    pub(super) fn finish_home_after_helpers_closed(&mut self) -> io::Result<()> {
        if self.run.spec().guard_claim.is_some()
            && !self.guard.as_ref().is_some_and(|guard| guard.is_settled())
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
        if self.run.home_marker().is_none() {
            self.run.recover_home_association()?;
        }
        ActivePlainHomeUse::recover_closed(self.run.home_marker().ok_or_else(refused)?)?;
        self.run.mark_home_settled()
    }

    #[cfg(test)]
    pub(super) fn run(&self) -> &PlainRun {
        &self.run
    }
}
