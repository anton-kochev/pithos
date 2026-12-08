//! Reopened guard owners can settle durable closure facts only.
use super::*;

struct RecoveryMember {
    pending: Option<PendingUse>,
    removal_attempted: bool,
}
impl RecoveryMember {
    fn new(phase: &PlainPhase) -> Self {
        Self {
            pending: None,
            removal_attempted: matches!(phase, PlainPhase::RemovalOpen(_) | PlainPhase::Removed(_)),
        }
    }
    fn cleanup(
        &mut self,
        gate: &TransitionGate,
        run: &mut GuardRun,
        kind: MemberKind,
        docker: &mut impl GuardDocker,
        control: &mut Supervisor,
    ) -> io::Result<()> {
        run.retry_uncertain()?;
        let member = run.member(kind).ok_or_else(refused)?;
        if member.settled {
            return Ok(());
        }
        let claim = member.claim.to_owned();
        match member.phase {
            PlainPhase::Prepared => run.recover_no_spawn(gate, kind)?,
            PlainPhase::CreateOpen => {
                if run.recover_no_spawn(gate, kind).is_err() {
                    let origin = run.spec().origin.clone();
                    require_origin(docker, &origin)?;
                    if self.pending.is_none() {
                        self.pending =
                            Some(AdmissionTxn::open_active(gate)?.recover_claim(&claim, &origin)?);
                    }
                    run.recover_created_closed(kind, self.pending.as_ref().ok_or_else(refused)?)?;
                }
            }
            PlainPhase::AttachOpen(_) => return Err(refused()),
            _ => {}
        }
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

pub(in crate::docker) struct GuardRecovery {
    run: GuardRun,
    holder: RecoveryMember,
    rules: Option<RecoveryMember>,
    control: Supervisor,
}
impl GuardRecovery {
    pub(in crate::docker) fn reopen(gate: &TransitionGate, claim: &str) -> io::Result<Self> {
        let run = GuardRun::reopen(gate, claim)?;
        let holder = RecoveryMember::new(run.member(MemberKind::Holder).ok_or_else(refused)?.phase);
        let rules = run
            .member(MemberKind::Rules)
            .map(|r| RecoveryMember::new(r.phase));
        let control =
            Supervisor::new(Limits::default(), Shutdown::new()).map_err(io::Error::other)?;
        Ok(Self {
            run,
            holder,
            rules,
            control,
        })
    }
    pub(in crate::docker) fn cleanup(
        &mut self,
        gate: &TransitionGate,
        docker: &mut impl GuardDocker,
    ) -> io::Result<()> {
        if self.control.is_in_flight() {
            let _ = self.control.poll();
            if self.control.is_in_flight() {
                return Err(refused());
            }
        }
        self.run.verify_gate(gate)?;
        self.run.retry_uncertain()?;
        if let Some(rules) = self.rules.as_mut() {
            rules.cleanup(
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
        self.holder.cleanup(
            gate,
            &mut self.run,
            MemberKind::Holder,
            docker,
            &mut self.control,
        )
    }
    pub(in crate::docker) fn observe_plain_closed(&mut self, plain: &PlainRun) -> io::Result<()> {
        self.run.retry_uncertain()?;
        self.run.observe_plain_closed(plain)
    }
    pub(in crate::docker) fn observe_managed_closed(
        &mut self,
        manifest: &crate::broker::resources::ResourceManifest,
    ) -> io::Result<()> {
        self.run.retry_uncertain()?;
        self.run.observe_managed_closed(manifest)
    }
    pub(in crate::docker) fn is_settled(&self) -> bool {
        self.run.is_settled()
    }
}
