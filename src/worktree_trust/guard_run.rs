//! Private local-closure evidence for the holder and its rules helper.
//! These records do not grant mount permission or recovered start authority.
use super::{
    Store,
    admission::{AdmissionTxn, EngineOrigin, PendingUse},
    plain_run::{PlainPhase, PlainRun, owner_directory, recover_owner_state, sync_owner_state},
    refused,
    transition::TransitionGate,
};
use crate::broker::{
    journal::State,
    resources::{GuardParentKind, ProbeKind, Resource, ResourceManifest, absolute_path, full_id},
};
use crate::docker::ImmutableImageId;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};
const MAX_STATE: usize = 16 * 1024;
const STATE: &str = "state";
#[cfg(test)]
thread_local! {static FAIL_NEXT_RULES_ASSOC:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}
#[cfg(test)]
pub(crate) fn fail_next_rules_association() {
    FAIL_NEXT_RULES_ASSOC.with(|flag| flag.set(true));
}
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
fn journal_id(id: &str) -> bool {
    valid_name(id) && id.len() <= 64 && !id.contains('.')
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum GuardOwner {
    Plain,
    Managed { directory: PathBuf, run: String },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuardSpec {
    pub origin: EngineOrigin,
    pub image: String,
    pub holder_claim: String,
    pub holder_name: String,
    pub owner: GuardOwner,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ConsumerLink {
    Plain {
        claim: String,
    },
    Managed {
        request: String,
        name: String,
        claim: String,
    },
}
impl ConsumerLink {
    pub(crate) fn claim(&self) -> &str {
        match self {
            Self::Plain { claim } | Self::Managed { claim, .. } => claim,
        }
    }
    fn valid(&self, owner: &GuardOwner) -> bool {
        full_id(self.claim())
            && match (self, owner) {
                (Self::Plain { .. }, GuardOwner::Plain) => true,
                (Self::Managed { request, name, .. }, GuardOwner::Managed { .. }) => {
                    journal_id(request) && valid_name(name)
                }
                _ => false,
            }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemberKind {
    Holder,
    Rules,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberState {
    phase: PlainPhase,
    settled: bool,
}
impl MemberState {
    fn prepared() -> Self {
        Self {
            phase: PlainPhase::Prepared,
            settled: false,
        }
    }
    fn valid(&self) -> bool {
        self.phase.id().is_none_or(full_id)
            && (!self.settled
                || matches!(self.phase, PlainPhase::NotSpawned | PlainPhase::Removed(_)))
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    claim: String,
    name: String,
    state: MemberState,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    spec: GuardSpec,
    holder: MemberState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    rules: Option<Rules>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    consumer: Option<ConsumerLink>,
    consumer_closed: bool,
}
impl Record {
    fn dependencies_closed(&self) -> bool {
        self.rules.as_ref().is_none_or(|r| r.state.settled)
            && (self.consumer.is_none() || self.consumer_closed)
    }
    fn validate(&self) -> io::Result<()> {
        let spec = &self.spec;
        spec.origin.validate()?;
        if self.version != 1
            || !full_id(&spec.holder_claim)
            || !valid_name(&spec.holder_name)
            || ImmutableImageId::new(&spec.image).is_err()
            || !self.holder.valid()
            || !match &spec.owner {
                GuardOwner::Plain => true,
                GuardOwner::Managed { directory, run } => {
                    directory.to_str().is_some_and(absolute_path) && journal_id(run)
                }
            }
        {
            return Err(refused("invalid guard owner association"));
        }
        if let Some(rules) = &self.rules {
            if !full_id(&rules.claim)
                || rules.claim == spec.holder_claim
                || !valid_name(&rules.name)
                || rules.name == spec.holder_name
                || !rules.state.valid()
                || !matches!(
                    self.holder.phase,
                    PlainPhase::AttachOpen(_)
                        | PlainPhase::Closed(_)
                        | PlainPhase::RemovalOpen(_)
                        | PlainPhase::Removed(_)
                )
                || rules
                    .state
                    .phase
                    .id()
                    .is_some_and(|id| Some(id) == self.holder.phase.id())
            {
                return Err(refused("invalid guard rules association"));
            }
        }
        if self.consumer_closed && self.consumer.is_none() {
            return Err(refused("missing guard consumer association"));
        }
        if let Some(consumer) = &self.consumer {
            if !consumer.valid(&spec.owner)
                || consumer.claim() == spec.holder_claim
                || self.rules.as_ref().is_none_or(|rules| {
                    !rules.state.settled
                        || !matches!(rules.state.phase, PlainPhase::Removed(_))
                        || consumer.claim() == rules.claim
                })
            {
                return Err(refused("invalid guard consumer association"));
            }
        }
        if (self.holder.settled
            || matches!(
                self.holder.phase,
                PlainPhase::RemovalOpen(_) | PlainPhase::Removed(_)
            ))
            && !self.dependencies_closed()
        {
            return Err(refused("guard dependents are not closed"));
        }
        Ok(())
    }
    fn bytes(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_STATE {
            return Err(refused("guard record too large"));
        }
        Ok(bytes)
    }
    fn load(store: &Store, claim: &str) -> io::Result<Self> {
        store.verify()?;
        let bytes = super::read_record_bounded(&store.dir, STATE, true, MAX_STATE)?;
        let record: Self =
            serde_json::from_slice(&bytes).map_err(|_| refused("invalid guard record"))?;
        record.validate()?;
        if record.spec.holder_claim != claim {
            return Err(refused("guard claim identity changed"));
        }
        Ok(record)
    }
    fn state_mut(&mut self, member: MemberKind) -> io::Result<&mut MemberState> {
        match member {
            MemberKind::Holder => Ok(&mut self.holder),
            MemberKind::Rules => self
                .rules
                .as_mut()
                .map(|r| &mut r.state)
                .ok_or_else(|| refused("guard rules not associated")),
        }
    }
}
pub(crate) struct MemberView<'a> {
    pub claim: &'a str,
    pub name: &'a str,
    pub phase: &'a PlainPhase,
    pub settled: bool,
}
pub(crate) struct GuardRun {
    store: Store,
    record: Record,
    recovered: bool,
    uncertain: Option<Record>,
}
impl GuardRun {
    pub(crate) fn prepare(gate: &TransitionGate, spec: GuardSpec) -> io::Result<Self> {
        let record = Record {
            version: 1,
            spec,
            holder: MemberState::prepared(),
            rules: None,
            consumer: None,
            consumer_closed: false,
        };
        let bytes = record.bytes()?;
        let store = owner_directory(gate, "guards", &record.spec.holder_claim, true)?;
        store.publish(STATE, &bytes)?;
        Ok(Self {
            store,
            record,
            recovered: false,
            uncertain: None,
        })
    }
    pub(crate) fn reopen(gate: &TransitionGate, claim: &str) -> io::Result<Self> {
        let store = owner_directory(gate, "guards", claim, false)?;
        let record = Record::load(&store, claim)?;
        recover_owner_state(&store, MAX_STATE)?;
        Ok(Self {
            store,
            record,
            recovered: true,
            uncertain: None,
        })
    }
    pub(crate) fn spec(&self) -> &GuardSpec {
        &self.record.spec
    }
    pub(crate) fn member(&self, kind: MemberKind) -> Option<MemberView<'_>> {
        match kind {
            MemberKind::Holder => Some(MemberView {
                claim: &self.record.spec.holder_claim,
                name: &self.record.spec.holder_name,
                phase: &self.record.holder.phase,
                settled: self.record.holder.settled,
            }),
            MemberKind::Rules => self.record.rules.as_ref().map(|r| MemberView {
                claim: &r.claim,
                name: &r.name,
                phase: &r.state.phase,
                settled: r.state.settled,
            }),
        }
    }
    pub(crate) fn consumer(&self) -> Option<&ConsumerLink> {
        self.record.consumer.as_ref()
    }
    pub(crate) fn dependencies_closed(&self) -> bool {
        self.record.dependencies_closed()
    }
    /// Record only positively established local facts. A durable phase is not
    /// permission to reissue the external operation that produced it.
    pub(crate) fn advance(&mut self, member: MemberKind, phase: PlainPhase) -> io::Result<()> {
        let mut next = self.record.clone();
        let state = next.state_mut(member)?;
        if !state.phase.can_advance(&phase, self.recovered) {
            return Err(refused("guard lifecycle transition refused"));
        }
        state.phase = phase;
        self.publish(next)
    }
    pub(crate) fn associate_rules(&mut self, claim: String, name: String) -> io::Result<()> {
        if self.recovered
            || self.record.rules.is_some()
            || self.record.consumer.is_some()
            || !matches!(self.record.holder.phase, PlainPhase::AttachOpen(_))
        {
            return Err(refused("guard rules association refused"));
        }
        #[cfg(test)]
        if FAIL_NEXT_RULES_ASSOC.with(|flag| flag.replace(false)) {
            return Err(io::Error::other("fixture guard association read failure"));
        }
        let mut next = self.record.clone();
        next.rules = Some(Rules {
            claim,
            name,
            state: MemberState::prepared(),
        });
        self.publish(next)
    }
    fn plain_link(&self, plain: &PlainRun) -> io::Result<ConsumerLink> {
        plain.verify_saved()?;
        let spec = plain.spec();
        if self.record.spec.owner != GuardOwner::Plain
            || spec.origin != self.record.spec.origin
            || spec.guard_claim.as_deref() != Some(self.record.spec.holder_claim.as_str())
            || self.record.holder.phase.id() != Some(spec.holder.as_str())
            || plain.registry_path()? != self.registry_path()?
        {
            return Err(refused("plain guard association changed"));
        }
        Ok(ConsumerLink::Plain {
            claim: spec.claim.clone(),
        })
    }
    pub(crate) fn link_plain(&mut self, plain: &PlainRun) -> io::Result<()> {
        if plain.phase() != &PlainPhase::Prepared || plain.mounts_settled() {
            return Err(refused("plain consumer is not prepared"));
        }
        self.link_consumer(self.plain_link(plain)?)
    }
    pub(crate) fn verify_plain_open(&self, plain: &PlainRun) -> io::Result<()> {
        let link = self.plain_link(plain)?;
        if self.recovered
            || self.uncertain.is_some()
            || self.record.consumer.as_ref() != Some(&link)
            || self.record.consumer_closed
            || plain.mounts_settled()
            || !matches!(self.record.holder.phase, PlainPhase::AttachOpen(_))
            || Record::load(&self.store, &self.record.spec.holder_claim)? != self.record
        {
            return Err(refused("plain guard link is not live"));
        }
        Ok(())
    }
    pub(crate) fn observe_plain_closed(&mut self, plain: &PlainRun) -> io::Result<()> {
        let link = self.plain_link(plain)?;
        if !plain.mounts_settled()
            || !matches!(
                plain.phase(),
                PlainPhase::NotSpawned | PlainPhase::Removed(_)
            )
        {
            return Err(refused("plain consumer closure not confirmed"));
        }
        // A positively unlinked record has no consumer to close. The exact
        // parent association is still checked above, including its closure.
        if self.record.consumer.is_none() {
            return Ok(());
        }
        self.mark_consumer_closed(&link)
    }
    fn managed_parent<'a>(
        &self,
        manifest: &'a ResourceManifest,
    ) -> io::Result<Option<(&'a Resource, ConsumerLink)>> {
        manifest.verify_saved().map_err(io::Error::other)?;
        let (kind, debt) = manifest
            .guard_for_claim(&self.record.spec.holder_claim)
            .ok_or_else(|| refused("managed guard debt missing"))?;
        let origin = EngineOrigin::from_digest(debt.selection.clone(), debt.daemon_id.clone())?;
        if self.record.spec.owner
            != (GuardOwner::Managed {
                directory: manifest.directory().to_owned(),
                run: manifest.run_id().into(),
            })
            || debt.holder_claim != self.record.spec.holder_claim
            || origin != self.record.spec.origin
        {
            return Err(refused("managed guard owner association changed"));
        }
        let Some(resource) = manifest
            .resources()
            .iter()
            .find(|r| r.request_id == debt.request)
        else {
            return Ok(None);
        };
        let holder = match (kind, &resource.spec.operation) {
            (
                GuardParentKind::Pi,
                ProbeKind::Pi {
                    holder: Some(id), ..
                },
            )
            | (
                GuardParentKind::Browser,
                ProbeKind::Browser {
                    holder: Some(id),
                    viewer: false,
                    ..
                },
            )
            | (
                GuardParentKind::Postgres,
                ProbeKind::Postgres {
                    holder: Some(id), ..
                },
            )
            | (
                GuardParentKind::App,
                ProbeKind::App {
                    holder: Some(id), ..
                },
            ) => id,
            _ => return Err(refused("managed guard parent kind changed")),
        };
        let claim = resource
            .mount_claim()
            .ok_or_else(|| refused("managed guard parent missing exact claims"))?;
        if resource.name != debt.name
            || resource.guard_claim() != Some(debt.holder_claim.as_str())
            || Some(holder.as_str()) != self.record.holder.phase.id()
            || resource.selection != debt.selection
            || resource.daemon_id != debt.daemon_id
        {
            return Err(refused("managed guard parent changed"));
        }
        Ok(Some((
            resource,
            ConsumerLink::Managed {
                request: resource.request_id.clone(),
                name: resource.name.clone(),
                claim: claim.to_owned(),
            },
        )))
    }
    pub(crate) fn link_managed(&mut self, manifest: &ResourceManifest) -> io::Result<()> {
        let (r, link) = self
            .managed_parent(manifest)?
            .ok_or_else(|| refused("managed guard parent not prepared"))?;
        if manifest
            .guard_for_claim(&self.record.spec.holder_claim)
            .is_none_or(|(_, debt)| debt.settled)
            || r.observed_id.is_some()
            || r.local_reaped
            || r.removed
            || r.mount_settled
            || r.indeterminate
            || r.not_spawned
            || !manifest
                .records()
                .iter()
                .any(|j| j.request_id() == r.request_id && j.state() == State::Running)
        {
            return Err(refused("managed guard parent not prepared"));
        }
        self.link_consumer(link)
    }
    pub(crate) fn verify_managed_open(&self, manifest: &ResourceManifest) -> io::Result<()> {
        let (r, link) = self
            .managed_parent(manifest)?
            .ok_or_else(|| refused("managed guard parent absent"))?;
        if self.recovered
            || self.uncertain.is_some()
            || self.record.consumer.as_ref() != Some(&link)
            || self.record.consumer_closed
            || manifest
                .guard_for_claim(&self.record.spec.holder_claim)
                .is_none_or(|(_, debt)| debt.settled)
            || r.removed
            || r.mount_settled
            || r.indeterminate
            || r.not_spawned
            || !matches!(self.record.holder.phase, PlainPhase::AttachOpen(_))
            || !manifest
                .records()
                .iter()
                .any(|j| j.request_id() == r.request_id && j.state() == State::Running)
            || Record::load(&self.store, &self.record.spec.holder_claim)? != self.record
        {
            return Err(refused("managed guard link not live"));
        }
        Ok(())
    }
    pub(crate) fn observe_managed_closed(&mut self, manifest: &ResourceManifest) -> io::Result<()> {
        match self.managed_parent(manifest)? {
            None if self.record.consumer.is_none() => Ok(()),
            Some((r, link))
                if r.local_reaped && r.removed && r.mount_settled && !r.indeterminate =>
            {
                if self.record.consumer.is_none() {
                    Ok(())
                } else {
                    self.mark_consumer_closed(&link)
                }
            }
            _ => Err(refused("managed guard consumer closure not confirmed")),
        }
    }
    /// Only the live, independently canary-proved owner may link a consumer.
    /// The record stores the association, not a replayable readiness grant.
    pub(crate) fn link_consumer(&mut self, link: ConsumerLink) -> io::Result<()> {
        if self.recovered
            || self.record.consumer.is_some()
            || !matches!(self.record.holder.phase, PlainPhase::AttachOpen(_))
        {
            return Err(refused("guard consumer association refused"));
        }
        let mut next = self.record.clone();
        next.consumer = Some(link);
        self.publish(next)
    }
    /// The caller establishes closure from the exact parent lifecycle record.
    pub(crate) fn mark_consumer_closed(&mut self, link: &ConsumerLink) -> io::Result<()> {
        if self.record.consumer.as_ref() != Some(link) {
            return Err(refused("guard consumer identity changed"));
        }
        let mut next = self.record.clone();
        next.consumer_closed = true;
        self.publish(next)
    }
    /// Publish only after independent mount-intent settlement succeeds.
    pub(crate) fn mark_settled(&mut self, member: MemberKind) -> io::Result<()> {
        let mut next = self.record.clone();
        next.state_mut(member)?.settled = true;
        self.publish(next)
    }
    pub(crate) fn is_settled(&self) -> bool {
        self.record.holder.settled && self.dependencies_closed()
    }
    pub(crate) fn retry_uncertain(&mut self) -> io::Result<()> {
        if let Some(next) = self.uncertain.clone() {
            self.publish(next)
        } else {
            Ok(())
        }
    }
    pub(crate) fn verify_gate(&self, gate: &TransitionGate) -> io::Result<()> {
        self.store.verify()?;
        if gate.active_registry()?.0.path != self.registry_path()? {
            return Err(refused("guard registry namespace changed"));
        }
        Ok(())
    }
    fn registry_path(&self) -> io::Result<PathBuf> {
        self.store
            .path
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("registry"))
            .ok_or_else(|| refused("invalid guard namespace"))
    }
    pub(crate) fn recover_no_spawn(
        &mut self,
        gate: &TransitionGate,
        kind: MemberKind,
    ) -> io::Result<()> {
        let member = self
            .member(kind)
            .ok_or_else(|| refused("guard member absent"))?;
        if !self.recovered
            || !matches!(member.phase, PlainPhase::Prepared | PlainPhase::CreateOpen)
            || gate.active_registry()?.0.path != self.registry_path()?
        {
            return Err(refused("guard recovery cannot prove no exec"));
        }
        let txn = AdmissionTxn::open_active(gate)?;
        txn.prove_prepared_for(member.claim, Some(&self.record.spec.origin))?;
        let mut next = self.record.clone();
        next.state_mut(kind)?.phase = PlainPhase::NotSpawned;
        self.publish(next)
    }
    pub(crate) fn recover_created_closed(
        &mut self,
        kind: MemberKind,
        pending: &PendingUse,
    ) -> io::Result<()> {
        let member = self
            .member(kind)
            .ok_or_else(|| refused("guard member absent"))?;
        if !self.recovered
            || member.phase != &PlainPhase::CreateOpen
            || !pending.matches_recovered(
                member.claim,
                &self.record.spec.origin,
                &self.registry_path()?,
            )
        {
            return Err(refused("guard recovery cannot prove create closure"));
        }
        let id = pending
            .recovered_id()
            .ok_or_else(|| refused("guard create receipt absent"))?;
        let mut next = self.record.clone();
        next.state_mut(kind)?.phase = PlainPhase::CreatedClosed(id.into());
        self.publish(next)
    }
    fn publish(&mut self, next: Record) -> io::Result<()> {
        let bytes = next.bytes()?;
        if self.uncertain.as_ref().is_some_and(|saved| saved != &next) {
            return Err(refused("retry uncertain guard state before advancing"));
        }
        let actual = Record::load(&self.store, &self.record.spec.holder_claim)?;
        let result = if actual == next {
            sync_owner_state(&self.store)
        } else if actual == self.record {
            self.store.replace_state(STATE, &bytes)
        } else {
            return Err(refused("guard state changed"));
        };
        match result {
            Ok(()) => {
                self.record = next;
                self.uncertain = None;
                Ok(())
            }
            Err(error) => {
                self.uncertain = Some(next);
                Err(error)
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guard_record_requires_explicit_dependency_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let gate = TransitionGate::active_fixture(&root).unwrap();
        let spec = spec();
        let record = GuardRun::prepare(&gate, spec.clone()).unwrap();
        let path = root
            .join(super::super::transition::ACTIVE_CONTROL_DIR)
            .join("guards")
            .join(&spec.holder_claim)
            .join("state");
        let bytes = std::fs::read(&path).unwrap();
        drop(record);
        for field in ["rules", "consumer"] {
            let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            value.as_object_mut().unwrap().remove(field);
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(
                GuardRun::reopen(&gate, &spec.holder_claim).is_err(),
                "missing {field} is not an explicit absence"
            );
        }
    }
    #[test]
    fn guard_recovery_uses_only_exact_prepared_or_confirmed_create_receipts() {
        for mode in ["prepared", "creating", "created", "attach"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let gate = TransitionGate::active_fixture(&root).unwrap();
            let mut spec = spec();
            let mut reserved = AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_helper_with_controls(&[], spec.origin.clone(), &[])
                .unwrap();
            spec.holder_claim = reserved.claim().into();
            let mut guard = GuardRun::prepare(&gate, spec.clone()).unwrap();
            guard
                .advance(MemberKind::Holder, PlainPhase::CreateOpen)
                .unwrap();
            if mode != "prepared" {
                reserved.begin_create().unwrap();
            }
            let id = "d".repeat(64);
            if matches!(mode, "created" | "attach") {
                reserved.record_created(&id).unwrap();
            }
            if mode == "attach" {
                guard
                    .advance(MemberKind::Holder, PlainPhase::CreatedClosed(id.clone()))
                    .unwrap();
                guard
                    .advance(MemberKind::Holder, PlainPhase::AttachOpen(id.clone()))
                    .unwrap();
            }
            drop(reserved);
            drop(guard);
            let mut guard = GuardRun::reopen(&gate, &spec.holder_claim).unwrap();
            if mode == "prepared" {
                guard.recover_no_spawn(&gate, MemberKind::Holder).unwrap();
                assert_eq!(
                    guard.member(MemberKind::Holder).unwrap().phase,
                    &PlainPhase::NotSpawned
                );
            } else {
                assert!(guard.recover_no_spawn(&gate, MemberKind::Holder).is_err());
                if matches!(mode, "created" | "attach") {
                    let pending = AdmissionTxn::open_active(&gate)
                        .unwrap()
                        .recover_claim(&spec.holder_claim, &spec.origin)
                        .unwrap();
                    let recovered = guard.recover_created_closed(MemberKind::Holder, &pending);
                    assert_eq!(recovered.is_ok(), mode == "created");
                    if mode == "created" {
                        assert_eq!(
                            guard.member(MemberKind::Holder).unwrap().phase,
                            &PlainPhase::CreatedClosed(id.clone())
                        );
                        assert!(
                            guard
                                .advance(MemberKind::Holder, PlainPhase::AttachOpen(id))
                                .is_err()
                        );
                    }
                } else {
                    assert!(
                        AdmissionTxn::open_active(&gate)
                            .unwrap()
                            .recover_claim(&spec.holder_claim, &spec.origin)
                            .is_err()
                    );
                }
            }
        }
    }
    fn spec() -> GuardSpec {
        GuardSpec {
            origin: EngineOrigin::new([4; 32], "fixture".into()).unwrap(),
            image: format!("sha256:{}", "a".repeat(64)),
            holder_claim: "b".repeat(64),
            holder_name: "pithos-holder".into(),
            owner: GuardOwner::Plain,
        }
    }
    #[test]
    fn guard_record_preserves_member_and_consumer_order_without_recovered_start() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let gate = TransitionGate::active_fixture(&root).unwrap();
        let spec = spec();
        let mut guard = GuardRun::prepare(&gate, spec.clone()).unwrap();
        let holder = "d".repeat(64);
        let rules = "e".repeat(64);
        let consumer = ConsumerLink::Plain {
            claim: "f".repeat(64),
        };
        assert!(GuardRun::reopen(&gate, &spec.holder_claim).is_err());
        assert!(
            guard
                .associate_rules("c".repeat(64), "pithos-rules".into())
                .is_err()
        );
        guard
            .advance(MemberKind::Holder, PlainPhase::CreateOpen)
            .unwrap();
        guard
            .advance(
                MemberKind::Holder,
                PlainPhase::CreatedClosed(holder.clone()),
            )
            .unwrap();
        guard
            .advance(MemberKind::Holder, PlainPhase::AttachOpen(holder.clone()))
            .unwrap();
        guard
            .associate_rules("c".repeat(64), "pithos-rules".into())
            .unwrap();
        assert!(guard.link_consumer(consumer.clone()).is_err());
        guard
            .advance(MemberKind::Rules, PlainPhase::CreateOpen)
            .unwrap();
        guard
            .advance(MemberKind::Rules, PlainPhase::CreatedClosed(rules.clone()))
            .unwrap();
        guard
            .advance(MemberKind::Rules, PlainPhase::AttachOpen(rules.clone()))
            .unwrap();
        guard
            .advance(MemberKind::Rules, PlainPhase::Closed(rules.clone()))
            .unwrap();
        guard
            .advance(MemberKind::Rules, PlainPhase::RemovalOpen(rules.clone()))
            .unwrap();
        guard
            .advance(MemberKind::Rules, PlainPhase::Removed(rules))
            .unwrap();
        guard.mark_settled(MemberKind::Rules).unwrap();
        guard.link_consumer(consumer.clone()).unwrap();
        assert!(
            guard
                .link_consumer(ConsumerLink::Plain {
                    claim: "1".repeat(64)
                })
                .is_err()
        );
        guard
            .advance(MemberKind::Holder, PlainPhase::Closed(holder.clone()))
            .unwrap();
        assert!(
            guard
                .advance(MemberKind::Holder, PlainPhase::RemovalOpen(holder.clone()))
                .is_err()
        );
        drop(guard);
        let mut guard = GuardRun::reopen(&gate, &spec.holder_claim).unwrap();
        assert!(!guard.is_settled());
        assert!(
            guard
                .advance(MemberKind::Holder, PlainPhase::AttachOpen(holder.clone()))
                .is_err()
        );
        assert!(
            guard
                .advance(MemberKind::Holder, PlainPhase::RemovalOpen(holder.clone()))
                .is_err()
        );
        guard.mark_consumer_closed(&consumer).unwrap();
        guard
            .advance(MemberKind::Holder, PlainPhase::RemovalOpen(holder.clone()))
            .unwrap();
        guard
            .advance(MemberKind::Holder, PlainPhase::Removed(holder))
            .unwrap();
        guard.mark_settled(MemberKind::Holder).unwrap();
        assert!(guard.is_settled());
    }
}
