//! Private plain-owner local closure record. A mount receipt alone cannot
//! establish whether the interactive client started or closed.
use super::{
    Store,
    admission::{AdmissionTxn, EngineOrigin, PendingUse, private_child},
    refused,
    transition::TransitionGate,
};
use crate::docker::{
    ImmutableImageId, VolumeName,
    home_lease::{ActivePlainHomeUse, HomeMarkerRef},
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};
const MAX_STATE: usize = 16 * 1024;
const STATE: &str = "state";
fn full_id(value: &str) -> bool {
    crate::broker::resources::full_id(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlainRunSpec {
    pub claim: String,
    pub origin: EngineOrigin,
    pub image: String,
    pub home: String,
    pub holder: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub guard_claim: Option<String>,
    pub name: String,
    pub home_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "phase",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum PlainPhase {
    Prepared,
    CreateOpen,
    NotSpawned,
    CreatedClosed(String),
    AttachOpen(String),
    Closed(String),
    RemovalOpen(String),
    Removed(String),
}

impl PlainRunSpec {
    fn validate(&self) -> io::Result<()> {
        self.origin.validate()?;
        if !full_id(&self.claim)
            || !full_id(&self.holder)
            || self
                .guard_claim
                .as_ref()
                .is_some_and(|claim| !full_id(claim) || claim == &self.claim)
            || ImmutableImageId::new(&self.image).is_err()
            || VolumeName::new(&self.home).is_err()
            || self.name.is_empty()
            || self.name.len() > 255
            || !self.name.as_bytes()[0].is_ascii_alphanumeric()
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            || !self
                .home_root
                .to_str()
                .is_some_and(crate::broker::resources::absolute_path)
        {
            return Err(refused("invalid plain run association"));
        }
        Ok(())
    }
}

impl PlainPhase {
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Self::CreatedClosed(id)
            | Self::AttachOpen(id)
            | Self::Closed(id)
            | Self::RemovalOpen(id)
            | Self::Removed(id) => Some(id),
            _ => None,
        }
    }
    pub(super) fn can_advance(&self, next: &Self, recovered: bool) -> bool {
        use PlainPhase::*;
        if self.id().is_some() && self.id() != next.id() {
            return false;
        }
        if recovered {
            return matches!(
                (self, next),
                (
                    CreatedClosed(_) | Closed(_) | RemovalOpen(_),
                    RemovalOpen(_)
                ) | (
                    CreatedClosed(_) | Closed(_) | RemovalOpen(_) | Removed(_),
                    Removed(_)
                )
            );
        }
        if self == next {
            return true;
        }
        matches!(
            (self, next),
            (Prepared, CreateOpen | NotSpawned)
                | (CreateOpen, NotSpawned | CreatedClosed(_))
                | (
                    CreatedClosed(_),
                    AttachOpen(_) | RemovalOpen(_) | Removed(_)
                )
                | (AttachOpen(_), Closed(_))
                | (Closed(_), RemovalOpen(_) | Removed(_))
                | (RemovalOpen(_), Removed(_))
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Settlement {
    Outstanding,
    MountsSettled,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    spec: PlainRunSpec,
    phase: PlainPhase,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    home_marker: Option<HomeMarkerRef>,
    settlement: Settlement,
}
impl Record {
    fn validate(&self) -> io::Result<()> {
        self.spec.validate()?;
        if self.version != 1
            || self.phase.id().is_some_and(|id| !full_id(id))
            || self.home_marker.as_ref().is_some_and(|m| {
                !m.matches(&self.spec.home_root, &self.spec.home, &self.spec.claim)
            })
            || (!matches!(self.phase, PlainPhase::Prepared | PlainPhase::NotSpawned)
                && self.home_marker.is_none())
            || (self.settlement != Settlement::Outstanding
                && !matches!(self.phase, PlainPhase::NotSpawned | PlainPhase::Removed(_)))
            || (self.settlement == Settlement::Complete && self.home_marker.is_none())
        {
            return Err(refused("invalid plain run closure state"));
        }
        Ok(())
    }
    fn bytes(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_STATE {
            return Err(refused("plain run state too large"));
        }
        Ok(bytes)
    }
    fn load(store: &Store, claim: &str) -> io::Result<Self> {
        store.verify()?;
        let bytes = super::read_record_bounded(&store.dir, STATE, true, MAX_STATE)?;
        let record: Self =
            serde_json::from_slice(&bytes).map_err(|_| refused("invalid plain run state"))?;
        record.validate()?;
        if record.spec.claim != claim {
            return Err(refused("plain run claim identity changed"));
        }
        Ok(record)
    }
}

/// Separate owner lock survives state replacement and mount-intent deletion.
/// Reopened owners can record removal only with independently established
/// closure, and cannot authorize create/attach or manufacture local closure.
pub(crate) struct PlainRun {
    store: Store,
    record: Record,
    recovered: bool,
    uncertain: Option<Record>,
}
impl PlainRun {
    fn directory(gate: &TransitionGate, claim: &str, create: bool) -> io::Result<Store> {
        owner_directory(gate, "plain", claim, create)
    }
}

/// A private per-claim lifecycle record, independent of the mount-intent
/// inode. Both owners keep the directory lock through settlement.
pub(super) fn owner_directory(
    gate: &TransitionGate,
    group: &str,
    claim: &str,
    create: bool,
) -> io::Result<Store> {
    if !matches!(group, "plain" | "guards") || !full_id(claim) {
        return Err(refused("invalid plain run claim"));
    }
    let (_registry, root) = gate.active_registry()?;
    let root = Store {
        dir: super::trusted_directory(&root, true)?,
        path: root,
    };
    // Only short namespace creation is serialized, never a session.
    FileExt::try_lock_exclusive(&root.dir)?;
    let parent = private_child(&root, group, create)?
        .ok_or_else(|| refused("plain run directory missing"))?;
    FileExt::unlock(&root.dir)?;
    FileExt::try_lock_exclusive(&parent.dir)?;
    if create {
        // Claims are never reused, even after an interrupted publication.
        match super::stat_at(&parent.dir, claim) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(refused("plain run claim already exists")),
        }
        super::mkdir_at(&parent.dir, claim)?;
        super::sync_directory_entry(&parent.dir)?;
    }
    let record =
        private_child(&parent, claim, false)?.ok_or_else(|| refused("plain run state missing"))?;
    FileExt::try_lock_exclusive(&record.dir)?;
    record.verify()?;
    Ok(record)
}
impl PlainRun {
    pub(crate) fn prepare(gate: &TransitionGate, spec: PlainRunSpec) -> io::Result<Self> {
        if spec.home_root != gate.active_home_root()? {
            return Err(refused("plain run home lease namespace changed"));
        }
        let record = Record {
            version: 1,
            spec,
            phase: PlainPhase::Prepared,
            home_marker: None,
            settlement: Settlement::Outstanding,
        };
        let bytes = record.bytes()?;
        let store = Self::directory(gate, &record.spec.claim, true)?;
        store.publish(STATE, &bytes)?;
        Ok(Self {
            store,
            record,
            recovered: false,
            uncertain: None,
        })
    }
    pub(crate) fn reopen(gate: &TransitionGate, claim: &str) -> io::Result<Self> {
        let store = Self::directory(gate, claim, false)?;
        let record = Record::load(&store, claim)?;
        if record.spec.home_root != gate.active_home_root()? {
            return Err(refused("plain run home lease namespace changed"));
        }
        recover_owner_state(&store, MAX_STATE)?;
        Ok(Self {
            store,
            record,
            recovered: true,
            uncertain: None,
        })
    }
    pub(crate) fn phase(&self) -> &PlainPhase {
        &self.record.phase
    }
    pub(crate) fn spec(&self) -> &PlainRunSpec {
        &self.record.spec
    }
    pub(super) fn verify_saved(&self) -> io::Result<()> {
        if self.uncertain.is_some()
            || Record::load(&self.store, &self.record.spec.claim)? != self.record
        {
            return Err(refused("plain run association is not durable"));
        }
        Ok(())
    }
    pub(crate) fn home_marker(&self) -> Option<&HomeMarkerRef> {
        self.record.home_marker.as_ref()
    }
    pub(crate) fn associate_home(&mut self, marker: HomeMarkerRef) -> io::Result<()> {
        if self.recovered
            || self.record.phase != PlainPhase::Prepared
            || self
                .record
                .home_marker
                .as_ref()
                .is_some_and(|saved| saved != &marker)
        {
            return Err(refused("plain run home association cannot change"));
        }
        let mut next = self.record.clone();
        next.home_marker = Some(marker);
        self.publish(next)
    }
    /// Only after admission's independent deletion barrier succeeds.
    pub(crate) fn mark_mount_settled(&mut self) -> io::Result<()> {
        let mut next = self.record.clone();
        if next.settlement == Settlement::Outstanding {
            next.settlement = Settlement::MountsSettled;
        }
        self.publish(next)
    }
    /// Only after the associated marker's exact deletion is durable. V1 has
    /// no positive pre-marker absence receipt. Mount settlement and a missing
    /// reference alone cannot establish home closure.
    pub(crate) fn mark_home_settled(&mut self) -> io::Result<()> {
        if self.record.settlement == Settlement::Outstanding {
            return Err(refused("plain mount settlement is not confirmed"));
        }
        let mut next = self.record.clone();
        next.settlement = Settlement::Complete;
        self.publish(next)
    }
    pub(crate) fn mounts_settled(&self) -> bool {
        self.record.settlement != Settlement::Outstanding
    }
    pub(crate) fn home_settled(&self) -> bool {
        self.record.settlement == Settlement::Complete
    }
    /// Persist a fact established by the live owner. Identical-phase retries
    /// acknowledge durability, not a fresh create/attach authorization. Closed
    /// or removed states require positive independent evidence from the caller.
    pub(crate) fn advance(&mut self, phase: PlainPhase) -> io::Result<()> {
        if !self.record.phase.can_advance(&phase, self.recovered) {
            return Err(refused("plain run lifecycle transition refused"));
        }
        let mut next = self.record.clone();
        next.phase = phase;
        self.publish(next)
    }
    pub(super) fn registry_path(&self) -> io::Result<PathBuf> {
        self.store
            .path
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("registry"))
            .ok_or_else(|| refused("invalid plain run namespace"))
    }
    /// A durable PREPARED receipt predates any Docker create, including an
    /// interruption after publishing the run's own create-open barrier.
    pub(crate) fn recover_no_spawn(&mut self, gate: &TransitionGate) -> io::Result<()> {
        if !self.recovered
            || !matches!(
                self.record.phase,
                PlainPhase::Prepared | PlainPhase::CreateOpen
            )
        {
            return Err(refused("plain recovery cannot prove no exec"));
        }
        let (store, _) = gate.active_registry()?;
        if store.path != self.registry_path()? {
            return Err(refused("plain recovery namespace changed"));
        }
        let txn = AdmissionTxn::open_active(gate)?;
        txn.prove_prepared_for(&self.record.spec.claim, Some(&self.record.spec.origin))?;
        let mut next = self.record.clone();
        next.phase = PlainPhase::NotSpawned;
        self.publish(next)
    }
    /// An exact host-confirmed receipt was durable before CreatedClosed and
    /// before any attach-open barrier. This restores only create closure.
    pub(crate) fn recover_created_closed(&mut self, pending: &PendingUse) -> io::Result<()> {
        if !self.recovered
            || self.record.phase != PlainPhase::CreateOpen
            || !pending.matches_recovered(
                &self.record.spec.claim,
                &self.record.spec.origin,
                &self.registry_path()?,
            )
        {
            return Err(refused("plain recovery cannot prove create closure"));
        }
        let id = pending
            .recovered_id()
            .ok_or_else(|| refused("missing confirmed create receipt"))?;
        let mut next = self.record.clone();
        next.phase = PlainPhase::CreatedClosed(id.into());
        self.publish(next)
    }
    pub(crate) fn recover_home_association(&mut self) -> io::Result<()> {
        if !self.recovered
            || self.record.phase != PlainPhase::NotSpawned
            || self.record.home_marker.is_some()
            || self.home_settled()
        {
            return Err(refused("plain home association recovery refused"));
        }
        let spec = self.record.spec.clone();
        let volume = VolumeName::new(&spec.home).map_err(io::Error::other)?;
        ActivePlainHomeUse::associate_existing(&spec.home_root, &volume, &spec.claim, |marker| {
            let mut next = self.record.clone();
            next.home_marker = Some(marker);
            self.publish(next)
        })
    }
    pub(crate) fn retry_uncertain(&mut self) -> io::Result<()> {
        if let Some(next) = self.uncertain.clone() {
            // A failed recovered association may not have replaced state at
            // all. Reacquire the exclusive lease and recapture exactly the
            // same marker before retrying its publication.
            if self.recovered && self.record.home_marker.is_none() && next.home_marker.is_some() {
                return self.recover_home_association();
            }
            self.publish(next)
        } else {
            Ok(())
        }
    }
    fn sync_state(store: &Store) -> io::Result<()> {
        sync_owner_state(store)
    }
    fn publish(&mut self, next: Record) -> io::Result<()> {
        let bytes = next.bytes()?;
        if self.uncertain.as_ref().is_some_and(|saved| saved != &next) {
            return Err(refused(
                "retry uncertain plain run state before changing it",
            ));
        }
        let actual = Record::load(&self.store, &self.record.spec.claim)?;
        let result = if actual == next {
            Self::sync_state(&self.store)
        } else if actual == self.record {
            self.store.replace_state(STATE, &bytes)
        } else {
            return Err(refused("plain run state changed"));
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

/// An interrupted replacement may leave unpublished scratch. Never infer
/// a lifecycle transition from it; reopen only the durable named state.
pub(super) fn recover_owner_state(store: &Store, maximum: usize) -> io::Result<()> {
    let mut scratch = None;
    for name in super::directory_names(&store.dir, 2)? {
        if name == STATE {
            continue;
        }
        if scratch.is_none()
            && name.strip_prefix(".new-").is_some_and(|s| {
                s.len() == 32
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        {
            store.validate_scratch(&name, maximum)?;
            scratch = Some(name);
        } else {
            return Err(refused("invalid lifecycle record directory entry"));
        }
    }
    if let Some(name) = scratch {
        super::unlink_at(&store.dir, &name)?;
    }
    sync_owner_state(store)
}
pub(super) fn sync_owner_state(store: &Store) -> io::Result<()> {
    super::open_at(
        &store.dir,
        STATE,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?
    .sync_all()?;
    store.sync_updates()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{VolumeName, home_lease::ActivePlainHomeUse};
    use std::{fs, path::Path};

    #[test]
    fn plain_run_record_cannot_redirect_active_home_leases() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let gate = TransitionGate::active_fixture(&root).unwrap();
        let mut selected = spec(&root);
        selected.home_root = root.join("alternate-home").join("leases");
        assert!(PlainRun::prepare(&gate, selected).is_err());
        let selected = spec(&root);
        let record = PlainRun::prepare(&gate, selected.clone()).unwrap();
        let mut redirected = record.record.clone();
        redirected.spec.home_root = root.join("alternate-home").join("leases");
        record
            .store
            .replace_state(STATE, &redirected.bytes().unwrap())
            .unwrap();
        drop(record);
        assert!(PlainRun::reopen(&gate, &selected.claim).is_err());
    }

    #[test]
    fn plain_run_records_mount_and_home_settlement_as_separate_barriers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let gate = TransitionGate::active_fixture(&root).unwrap();
        let spec = spec(&root);
        let mut record = PlainRun::prepare(&gate, spec.clone()).unwrap();
        let volume = VolumeName::new(&spec.home).unwrap();
        let home = ActivePlainHomeUse::acquire(&spec.home_root, &volume, &spec.claim).unwrap();
        record
            .associate_home(home.reference(&volume, &spec.claim).unwrap())
            .unwrap();
        assert!(record.mark_mount_settled().is_err());
        assert!(record.mark_home_settled().is_err());
        record.advance(PlainPhase::NotSpawned).unwrap();
        assert!(record.mark_home_settled().is_err());
        record.mark_mount_settled().unwrap();
        assert!(record.mounts_settled());
        assert!(!record.home_settled());
        drop(record);
        home.finish().unwrap();
        let mut record = PlainRun::reopen(&gate, &spec.claim).unwrap();
        assert!(record.mounts_settled());
        assert!(!record.home_settled());
        record.mark_home_settled().unwrap();
        drop(record);
        let record = PlainRun::reopen(&gate, &spec.claim).unwrap();
        assert!(record.mounts_settled() && record.home_settled());
    }

    #[test]
    fn plain_run_retries_same_durable_barrier_without_reauthorizing_work() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let gate = TransitionGate::active_fixture(&root).unwrap();
        let spec = spec(&root);
        let mut record = PlainRun::prepare(&gate, spec.clone()).unwrap();
        let volume = VolumeName::new(&spec.home).unwrap();
        let home = ActivePlainHomeUse::acquire(&spec.home_root, &volume, &spec.claim).unwrap();
        record
            .associate_home(home.reference(&volume, &spec.claim).unwrap())
            .unwrap();
        record.advance(PlainPhase::CreateOpen).unwrap();
        let id = "d".repeat(64);
        record
            .advance(PlainPhase::CreatedClosed(id.clone()))
            .unwrap();
        super::super::fail_next_publication_sync();
        assert!(record.advance(PlainPhase::AttachOpen(id.clone())).is_err());
        assert_eq!(record.phase(), &PlainPhase::CreatedClosed(id.clone()));
        assert_eq!(
            Record::load(&record.store, &spec.claim).unwrap().phase,
            PlainPhase::AttachOpen(id.clone())
        );
        assert!(record.advance(PlainPhase::Removed(id.clone())).is_err());
        record.advance(PlainPhase::AttachOpen(id.clone())).unwrap();
        record.advance(PlainPhase::Closed(id.clone())).unwrap();
        record.advance(PlainPhase::Removed(id.clone())).unwrap();
        drop(record);
        drop(home);
        assert_eq!(
            PlainRun::reopen(&gate, &spec.claim).unwrap().phase(),
            &PlainPhase::Removed(id)
        );
    }
    fn spec(root: &Path) -> PlainRunSpec {
        PlainRunSpec {
            claim: "a".repeat(64),
            origin: EngineOrigin::new([7; 32], "fixture-daemon".into()).unwrap(),
            image: format!("sha256:{}", "b".repeat(64)),
            home: "pithos-home-demo".into(),
            holder: "c".repeat(64),
            guard_claim: None,
            name: "pithos-demo-42".into(),
            home_root: root
                .join(super::super::transition::ACTIVE_CONTROL_DIR)
                .join("home-leases"),
        }
    }
    #[test]
    fn released_no_spawn_run_associates_only_an_existing_exact_home_marker() {
        use super::super::mounts::HostBind;
        for mode in ["missing", "valid", "partial", "sync", "before"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let gate = TransitionGate::active_fixture(&root).unwrap();
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            let mut spec = spec(&root);
            let pending = AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(
                    &[HostBind::same_path(&workspace)],
                    Some(spec.origin.clone()),
                )
                .unwrap();
            spec.claim = pending.claim().into();
            let run = PlainRun::prepare(&gate, spec.clone()).unwrap();
            let volume = VolumeName::new(&spec.home).unwrap();
            let live_home = if mode != "missing" {
                Some(ActivePlainHomeUse::acquire(&spec.home_root, &volume, &spec.claim).unwrap())
            } else {
                None
            };
            let reference = live_home
                .as_ref()
                .map(|home| home.reference(&volume, &spec.claim).unwrap());
            drop(run);
            drop(pending);
            let mut run = PlainRun::reopen(&gate, &spec.claim).unwrap();
            run.recover_no_spawn(&gate).unwrap();
            assert!(run.home_marker().is_none());
            assert!(run.recover_home_association().is_err()); // live lease or missing namespace
            drop(live_home);
            if mode == "missing" {
                assert!(!spec.home_root.exists());
                assert!(run.recover_home_association().is_err());
                assert!(run.home_marker().is_none());
                AdmissionTxn::open_active(&gate)
                    .unwrap()
                    .settle_no_spawn_claim(&spec.claim)
                    .unwrap();
                run.mark_mount_settled().unwrap();
                assert!(run.mark_home_settled().is_err());
                assert!(!run.home_settled());
                continue;
            }
            let key = fs::read_dir(&spec.home_root)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let marker = key.join("uses").join(format!("plain-{}", spec.claim));
            if mode == "partial" {
                fs::write(&marker, b"partial").unwrap();
                assert!(run.recover_home_association().is_err());
                assert!(run.home_marker().is_none());
                assert!(marker.exists());
                continue;
            }
            if mode == "before" {
                super::super::fail_next_replacement();
                assert!(run.recover_home_association().is_err());
                assert!(run.home_marker().is_none());
                let sibling =
                    ActivePlainHomeUse::acquire(&spec.home_root, &volume, &"e".repeat(64)).unwrap();
                assert!(run.retry_uncertain().is_err());
                assert!(
                    Record::load(&run.store, &spec.claim)
                        .unwrap()
                        .home_marker
                        .is_none()
                );
                drop(sibling);
                run.retry_uncertain().unwrap();
                assert!(
                    key.join("uses")
                        .join(format!("plain-{}", "e".repeat(64)))
                        .exists()
                );
            } else if mode == "sync" {
                super::super::fail_next_publication_sync();
                assert!(run.recover_home_association().is_err());
                drop(run);
                run = PlainRun::reopen(&gate, &spec.claim).unwrap();
            } else {
                run.recover_home_association().unwrap();
            }
            assert_eq!(run.home_marker(), reference.as_ref());
            assert!(marker.exists());
            assert!(!run.home_settled());
            assert!(run.advance(PlainPhase::CreateOpen).is_err());
            AdmissionTxn::open_active(&gate)
                .unwrap()
                .settle_no_spawn_claim(&spec.claim)
                .unwrap();
            run.mark_mount_settled().unwrap();
            ActivePlainHomeUse::recover_closed(run.home_marker().unwrap()).unwrap();
            run.mark_home_settled().unwrap();
            assert!(!marker.exists());
        }
    }

    #[test]
    fn released_plain_run_recovers_only_positive_prepared_or_confirmed_create_evidence() {
        use super::super::mounts::HostBind;
        for mode in [
            "prepared",
            "prepared-swept",
            "barrier-only",
            "creating",
            "created",
            "attach",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let gate = TransitionGate::active_fixture(&root).unwrap();
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            let mut spec = spec(&root);
            let mut pending = AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(
                    &[HostBind::same_path(&workspace)],
                    Some(spec.origin.clone()),
                )
                .unwrap();
            spec.claim = pending.claim().into();
            let mut run = PlainRun::prepare(&gate, spec.clone()).unwrap();
            let home = ActivePlainHomeUse::acquire(
                &spec.home_root,
                &VolumeName::new(&spec.home).unwrap(),
                &spec.claim,
            )
            .unwrap();
            run.associate_home(
                home.reference(&VolumeName::new(&spec.home).unwrap(), &spec.claim)
                    .unwrap(),
            )
            .unwrap();
            if !mode.starts_with("prepared") {
                run.advance(PlainPhase::CreateOpen).unwrap();
            }
            if matches!(mode, "creating" | "created" | "attach") {
                pending.begin_create().unwrap();
            }
            let id = "d".repeat(64);
            if matches!(mode, "created" | "attach") {
                pending.record_created(&id).unwrap();
            }
            if mode == "attach" {
                run.advance(PlainPhase::CreatedClosed(id.clone())).unwrap();
                run.advance(PlainPhase::AttachOpen(id.clone())).unwrap();
            }
            drop(run);
            drop(home);
            drop(pending);
            if mode == "prepared-swept" {
                AdmissionTxn::open_active(&gate)
                    .unwrap()
                    .recover_released_prepared()
                    .unwrap();
            }
            let mut run = PlainRun::reopen(&gate, &spec.claim).unwrap();
            assert!(run.advance(PlainPhase::NotSpawned).is_err());
            if matches!(mode, "prepared" | "prepared-swept" | "barrier-only") {
                run.recover_no_spawn(&gate).unwrap();
                assert_eq!(run.phase(), &PlainPhase::NotSpawned);
                assert!(run.advance(PlainPhase::CreateOpen).is_err());
            } else {
                assert!(run.recover_no_spawn(&gate).is_err());
                if matches!(mode, "created" | "attach") {
                    let pending = AdmissionTxn::open_active(&gate)
                        .unwrap()
                        .recover_claim(&spec.claim, &spec.origin)
                        .unwrap();
                    if mode == "created" {
                        run.recover_created_closed(&pending).unwrap();
                        assert_eq!(run.phase(), &PlainPhase::CreatedClosed(id.clone()));
                        assert!(run.advance(PlainPhase::AttachOpen(id)).is_err());
                    } else {
                        assert!(run.recover_created_closed(&pending).is_err());
                        assert_eq!(run.phase(), &PlainPhase::AttachOpen(id));
                    }
                } else {
                    assert_eq!(run.phase(), &PlainPhase::CreateOpen);
                }
            }
            assert!(!run.mounts_settled());
            assert!(!run.home_settled());
        }
    }

    #[test]
    fn plain_run_requires_durable_local_closure_before_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let gate = TransitionGate::active_fixture(&root).unwrap();
        let spec = spec(&root);
        let mut record = PlainRun::prepare(&gate, spec.clone()).unwrap();
        assert_eq!(record.phase(), &PlainPhase::Prepared);
        assert!(PlainRun::prepare(&gate, spec.clone()).is_err());
        assert!(PlainRun::reopen(&gate, &spec.claim).is_err());
        assert!(
            record.advance(PlainPhase::CreateOpen).is_err(),
            "home marker must be associated first"
        );
        let volume = VolumeName::new(&spec.home).unwrap();
        let home = ActivePlainHomeUse::acquire(&spec.home_root, &volume, &spec.claim).unwrap();
        record
            .associate_home(home.reference(&volume, &spec.claim).unwrap())
            .unwrap();
        record.advance(PlainPhase::CreateOpen).unwrap();
        let id = "d".repeat(64);
        record
            .advance(PlainPhase::CreatedClosed(id.clone()))
            .unwrap();
        assert!(
            record
                .advance(PlainPhase::AttachOpen("e".repeat(64)))
                .is_err()
        );
        record.advance(PlainPhase::AttachOpen(id.clone())).unwrap();
        assert!(record.advance(PlainPhase::Removed(id.clone())).is_err());
        drop(record);
        drop(home);
        assert!(PlainRun::prepare(&gate, spec.clone()).is_err());
        let mut record = PlainRun::reopen(&gate, &spec.claim).unwrap();
        assert_eq!(record.phase(), &PlainPhase::AttachOpen(id.clone()));
        assert!(record.advance(PlainPhase::AttachOpen(id.clone())).is_err());
        assert!(
            record
                .advance(PlainPhase::CreatedClosed(id.clone()))
                .is_err()
        );
        assert!(record.advance(PlainPhase::Removed(id.clone())).is_err());
        assert!(
            record.advance(PlainPhase::Closed(id.clone())).is_err(),
            "recovery cannot infer local attach closure"
        );
        drop(record);
        let record = PlainRun::reopen(&gate, &spec.claim).unwrap();
        assert_eq!(record.phase(), &PlainPhase::AttachOpen(id));
        assert!(
            fs::metadata(
                root.join(super::super::transition::ACTIVE_CONTROL_DIR)
                    .join("plain")
                    .join(spec.claim)
                    .join("state")
            )
            .is_ok()
        );
    }
}
