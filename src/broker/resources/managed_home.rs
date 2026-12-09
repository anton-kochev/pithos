//! Exact home association under the managed run's existing manifest lease.
//! No receipt reconstructs live admission or authorizes consumer dispatch.

use super::{
    GuardParentKind, PiGuardDebt, PiHostAccess, ProbeKind, Resource, ResourceError,
    ResourceManifest, State, absolute_path, check_file, full_id,
};
use crate::{
    broker::runtime::{
        ACCOUNT_REQUEST, CREDENTIAL_REQUEST, HOME_REQUEST, PI_REQUEST, PROVISION_REQUEST,
    },
    docker::{
        VolumeName,
        home_lease::{ActivePlainHomeUse, HomeMarkerRef},
    },
    worktree_trust::{Identity, admission::EngineOrigin, transition::TransitionGate},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

pub(super) const NAME: &str = "managed-home-v1.json";
const MAX_BYTES: usize = 16 * 1024;

thread_local! {
    static PUBLICATION_FAULT: std::cell::Cell<Option<(Phase, bool)>> = const { std::cell::Cell::new(None) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    Prepared,
    Held,
    ConsumersClosed,
    Complete,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ConsumerScope {
    #[default]
    Fixed,
    FixedAndPi,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    run_id: String,
    directory: PathBuf,
    directory_identity: Identity,
    home_root: PathBuf,
    claim: String,
    volume: String,
    origin: EngineOrigin,
    scope: ConsumerScope,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    marker: Option<HomeMarkerRef>,
}

impl Record {
    fn bytes(&self) -> Result<Vec<u8>, ResourceError> {
        if self.version != 1
            || !full_id(&self.claim)
            || !self.directory_identity.valid()
            || !self.directory.to_str().is_some_and(absolute_path)
            || !self.home_root.to_str().is_some_and(absolute_path)
            || VolumeName::new(&self.volume).is_err()
            || self.origin.validate().is_err()
            || match self.phase {
                Phase::Prepared => self.marker.is_some(),
                Phase::Held | Phase::ConsumersClosed | Phase::Complete => {
                    !self.marker.as_ref().is_some_and(|marker| {
                        marker.matches_exclusive(&self.home_root, &self.volume, &self.claim)
                    })
                }
            }
        {
            return Err(ResourceError::Invalid);
        }
        let bytes = serde_json::to_vec(self).map_err(|_| ResourceError::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(ResourceError::Invalid);
        }
        Ok(bytes)
    }
    fn verify_manifest(&self, manifest: &ResourceManifest) -> Result<(), ResourceError> {
        manifest.verify_saved()?;
        if self.directory != manifest.directory()
            || self.run_id != manifest.run_id()
            || self.directory_identity != Identity::capture(&manifest.directory_file)?
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }
    fn load(manifest: &ResourceManifest) -> Result<Self, ResourceError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(manifest.directory().join(NAME))?;
        check_file(&file)?;
        let mut bytes = Vec::new();
        (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        let record: Self = serde_json::from_slice(&bytes).map_err(|_| ResourceError::Invalid)?;
        if record.bytes()? != bytes {
            return Err(ResourceError::Invalid);
        }
        record.verify_manifest(manifest)?;
        file.sync_all()?;
        manifest.directory_file.sync_all()?;
        Ok(record)
    }
    fn save(&self, manifest: &ResourceManifest, fresh: bool) -> Result<(), ResourceError> {
        self.verify_manifest(manifest)?;
        let bytes = self.bytes()?;
        let mut scratch = tempfile::NamedTempFile::new_in(manifest.directory())?;
        check_file(scratch.as_file())?;
        scratch.write_all(&bytes)?;
        scratch.as_file().sync_all()?;
        let path = manifest.directory().join(NAME);
        if PUBLICATION_FAULT.get() == Some((self.phase, false)) {
            PUBLICATION_FAULT.set(None);
            return Err(ResourceError::Storage);
        }
        if fresh {
            scratch
                .persist_noclobber(path)
                .map_err(|_| ResourceError::Storage)?;
        } else {
            scratch.persist(path).map_err(|_| ResourceError::Storage)?;
        }
        if PUBLICATION_FAULT.get() == Some((self.phase, true)) {
            PUBLICATION_FAULT.set(None);
            return Err(ResourceError::Storage);
        }
        manifest.directory_file.sync_all()?;
        if Self::load(manifest)? != *self {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }
}

pub(crate) struct ManagedHome {
    record: Record,
    attempted: bool,
    lease: Option<ActivePlainHomeUse>,
    pending: Option<Record>,
    finish_attempted: bool,
    marker_removed: bool,
}
impl ManagedHome {
    fn prepare(
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        volume: &VolumeName,
        origin: EngineOrigin,
    ) -> Result<Self, ResourceError> {
        Self::prepare_for_runtime(manifest, gate, volume, origin, ConsumerScope::Fixed)
    }

    pub(crate) fn prepare_for_runtime(
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        volume: &VolumeName,
        origin: EngineOrigin,
        scope: ConsumerScope,
    ) -> Result<Self, ResourceError> {
        if !manifest.journal.freshly_initialized()
            || !manifest.records().is_empty()
            || !manifest.resources().is_empty()
            || manifest.snapshot.guards().next().is_some()
        {
            return Err(ResourceError::Invalid);
        }
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|_| ResourceError::Storage)?;
        let record = Record {
            version: 1,
            run_id: manifest.run_id().into(),
            directory: manifest.directory().to_owned(),
            directory_identity: Identity::capture(&manifest.directory_file)?,
            home_root: gate.active_home_root()?,
            claim: random.iter().map(|b| format!("{b:02x}")).collect(),
            volume: volume.as_str().into(),
            origin,
            scope,
            phase: Phase::Prepared,
            marker: None,
        };
        record.save(manifest, true)?;
        Ok(Self {
            record,
            attempted: false,
            lease: None,
            pending: None,
            finish_attempted: false,
            marker_removed: false,
        })
    }
    pub(crate) fn permits_pi(&self) -> bool {
        self.record.scope == ConsumerScope::FixedAndPi
    }

    pub(crate) fn acquire(
        &mut self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
    ) -> Result<(), ResourceError> {
        if self.attempted
            || self.record.phase != Phase::Prepared
            || self.record.home_root != gate.active_home_root()?
            || Record::load(manifest)? != self.record
        {
            return Err(ResourceError::Invalid);
        }
        self.attempted = true;
        let volume = VolumeName::new(&self.record.volume).map_err(|_| ResourceError::Invalid)?;
        let lease =
            ActivePlainHomeUse::acquire_in_account(gate, &volume, &self.record.claim, true)?;
        self.lease = Some(lease);
        let reference = self
            .lease
            .as_ref()
            .ok_or(ResourceError::Invalid)?
            .reference(&volume, &self.record.claim)?;
        let mut next = self.record.clone();
        next.phase = Phase::Held;
        next.marker = Some(reference);
        self.publish(manifest, next)
    }

    fn publish(&mut self, manifest: &ResourceManifest, next: Record) -> Result<(), ResourceError> {
        if self.pending.is_some() {
            return Err(ResourceError::Invalid);
        }
        self.pending = Some(next);
        self.retry_publication(manifest)
    }

    fn retry_publication(&mut self, manifest: &ResourceManifest) -> Result<(), ResourceError> {
        let Some(next) = self.pending.as_ref() else {
            return Ok(());
        };
        let saved = Record::load(manifest)?;
        if saved == self.record {
            next.save(manifest, false)?;
        } else if saved != *next {
            return Err(ResourceError::Invalid);
        }
        self.record = self.pending.take().ok_or(ResourceError::Invalid)?;
        Ok(())
    }

    /// Validate only the explicitly selected generated consumer scope.
    /// Neither a matching volume name nor a later empty scan substitutes for
    /// independent manifest, guard and mount-claim settlement.
    pub(crate) fn verify_binding(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
    ) -> Result<(), ResourceError> {
        if self.record.home_root != gate.active_home_root()? {
            return Err(ResourceError::Invalid);
        }
        let saved = Record::load(manifest)?;
        for (kind, debt) in manifest.snapshot.guards() {
            if !self.permits_pi()
                || kind != GuardParentKind::Pi
                || debt.request != PI_REQUEST
                || debt.holder_claim == self.record.claim
                || EngineOrigin::from_digest(debt.selection.clone(), debt.daemon_id.clone())?
                    != self.record.origin
            {
                return Err(ResourceError::Invalid);
            }
        }
        let mut kinds = std::collections::BTreeSet::new();
        for row in manifest.resources() {
            let kind = match &row.spec.operation {
                ProbeKind::Provision { volume } if volume == &self.record.volume => {
                    PROVISION_REQUEST
                }
                ProbeKind::Account => ACCOUNT_REQUEST,
                ProbeKind::Home { volume } if volume == &self.record.volume => HOME_REQUEST,
                ProbeKind::Credential { .. } => CREDENTIAL_REQUEST,
                ProbeKind::Pi {
                    home_volume,
                    guard_claim: Some(_),
                    host_access: PiHostAccess::Offline,
                    network: None,
                    browser: None,
                    extension_source: None,
                    extensions_list_source: None,
                    web_search_source: None,
                    ..
                } if self.permits_pi() && home_volume == &self.record.volume => PI_REQUEST,
                _ => return Err(ResourceError::Invalid),
            };
            if row.request_id != kind
                || !kinds.insert(kind)
                || row
                    .mount_claim()
                    .is_none_or(|claim| claim == self.record.claim)
                || EngineOrigin::from_digest(row.selection.clone(), row.daemon_id.clone())?
                    != self.record.origin
            {
                return Err(ResourceError::Invalid);
            }
        }
        if saved != self.record && self.pending.as_ref() != Some(&saved) {
            return Err(ResourceError::Invalid);
        }
        let expected = self.pending.as_ref().unwrap_or(&self.record);
        if let Some(lease) = &self.lease {
            let volume = VolumeName::new(&expected.volume).map_err(|_| ResourceError::Invalid)?;
            if expected.marker.as_ref() != Some(&lease.reference(&volume, &expected.claim)?) {
                return Err(ResourceError::Invalid);
            }
        } else if !self.finish_attempted
            || self.record.phase == Phase::Prepared
            || self.record.phase == Phase::Held
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }

    pub(crate) fn verify_held(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        volume: &VolumeName,
        origin: &EngineOrigin,
    ) -> Result<(), ResourceError> {
        self.verify_binding(manifest, gate)?;
        if self.pending.is_some()
            || self.record.phase != Phase::Held
            || self.lease.is_none()
            || manifest.snapshot.guards().next().is_some()
            || manifest
                .resources()
                .iter()
                .any(|row| row.request_id == PI_REQUEST)
            || self.record.volume != volume.as_str()
            || self.record.origin != *origin
            || !manifest.is_settled()
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }

    pub(crate) fn verify_fixed_dispatch(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
        row: &Resource,
    ) -> Result<(), ResourceError> {
        if manifest.snapshot.guards().next().is_some() || row.request_id == PI_REQUEST {
            return Err(ResourceError::Invalid);
        }
        self.verify_dispatch(manifest, gate, origin, row)
    }

    pub(crate) fn verify_before_consumer(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
    ) -> Result<(), ResourceError> {
        let volume = VolumeName::new(&self.record.volume).map_err(|_| ResourceError::Invalid)?;
        self.verify_held(manifest, gate, &volume, origin)
    }

    pub(crate) fn verify_pi_before_guard(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
    ) -> Result<(), ResourceError> {
        if !self.permits_pi() {
            return Err(ResourceError::Invalid);
        }
        self.verify_before_consumer(manifest, gate, origin)
    }

    pub(crate) fn verify_pi_guard_dispatch(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        debt: &PiGuardDebt,
    ) -> Result<(), ResourceError> {
        self.verify_binding(manifest, gate)?;
        if !self.permits_pi()
            || self.pending.is_some()
            || self.record.phase != Phase::Held
            || self.lease.is_none()
            || debt.settled
            || manifest.snapshot.guard(GuardParentKind::Pi) != Some(debt)
            || manifest.resources().iter().any(|row| {
                row.request_id == PI_REQUEST
                    || !row.local_reaped
                    || !row.removed
                    || !row.mount_settled
                    || row.indeterminate
            })
            || manifest.records().iter().any(|record| {
                !matches!(
                    record.state(),
                    State::Succeeded | State::Failed | State::Cancelled
                )
            })
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }

    pub(crate) fn verify_pi_dispatch(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
        row: &Resource,
    ) -> Result<(), ResourceError> {
        if !self.permits_pi()
            || row.request_id != PI_REQUEST
            || !manifest
                .snapshot
                .guard(GuardParentKind::Pi)
                .is_some_and(|debt| !debt.settled && debt.matches_resource(row))
        {
            return Err(ResourceError::Invalid);
        }
        self.verify_dispatch(manifest, gate, origin, row)
    }

    /// Check the exact currently opening consumer, not a reopened or unrelated
    /// resource row. Called at the existing create/start barriers.
    fn verify_dispatch(
        &self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
        row: &Resource,
    ) -> Result<(), ResourceError> {
        self.verify_binding(manifest, gate)?;
        if self.pending.is_some()
            || self.record.phase != Phase::Held
            || self.lease.is_none()
            || self.record.origin != *origin
            || row.local_reaped
            || row.removed
            || row.not_spawned
            || row.indeterminate
            || row.mount_settled
        {
            return Err(ResourceError::Invalid);
        }
        let current = manifest
            .resources()
            .iter()
            .find(|saved| saved.request_id == row.request_id)
            .ok_or(ResourceError::Invalid)?;
        if serde_json::to_vec(current).map_err(|_| ResourceError::Invalid)?
            != serde_json::to_vec(row).map_err(|_| ResourceError::Invalid)?
            || manifest.resources().iter().any(|other| {
                other.request_id != row.request_id
                    && (!other.local_reaped
                        || !other.removed
                        || !other.mount_settled
                        || other.indeterminate)
            })
            || !manifest.records().iter().any(|record| {
                record.request_id() == row.request_id && record.state() == State::Running
            })
            || manifest.records().iter().any(|record| {
                record.request_id() != row.request_id
                    && !matches!(
                        record.state(),
                        State::Succeeded | State::Failed | State::Cancelled
                    )
            })
        {
            return Err(ResourceError::Invalid);
        }
        Ok(())
    }

    fn finish_without_dispatch(
        &mut self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
    ) -> Result<(), ResourceError> {
        if !manifest.records().is_empty() || !manifest.resources().is_empty() {
            return Err(ResourceError::Invalid);
        }
        self.finish_consumers(manifest, gate, origin)
    }

    /// The runtime must retain the original local owner, reap all clients and
    /// positively reconcile each dispatched consumer before calling this.
    pub(crate) fn finish_consumers(
        &mut self,
        manifest: &ResourceManifest,
        gate: &TransitionGate,
        origin: &EngineOrigin,
    ) -> Result<(), ResourceError> {
        self.verify_binding(manifest, gate)?;
        if self.record.origin != *origin || !manifest.is_settled() {
            return Err(ResourceError::Invalid);
        }
        self.retry_publication(manifest)?;
        if self.record.phase == Phase::Held {
            let mut next = self.record.clone();
            next.phase = Phase::ConsumersClosed;
            self.publish(manifest, next)?;
        }
        if self.record.phase == Phase::Complete {
            return Ok(());
        }
        if self.record.phase != Phase::ConsumersClosed {
            return Err(ResourceError::Invalid);
        }
        if !self.marker_removed {
            if let Some(lease) = self.lease.take() {
                self.finish_attempted = true;
                lease.finish()?;
            } else if self.finish_attempted {
                ActivePlainHomeUse::recover_closed(
                    self.record.marker.as_ref().ok_or(ResourceError::Invalid)?,
                )?;
            } else {
                return Err(ResourceError::Invalid);
            }
            self.marker_removed = true;
        }
        let mut next = self.record.clone();
        next.phase = Phase::Complete;
        self.publish(manifest, next)
    }
}

#[test]
fn active_managed_home_requires_the_exact_receipt_and_origin() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let account = tempfile::tempdir().unwrap();
    let gate = TransitionGate::active_fixture(&account.path().canonicalize().unwrap()).unwrap();
    let run = tempfile::tempdir().unwrap();
    fs::set_permissions(run.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let volume = VolumeName::new("pi-home").unwrap();
    let origin = EngineOrigin::new([7; 32], "fixture-engine".into()).unwrap();
    let manifest = ResourceManifest::open(run.path(), "run-1").unwrap();
    let mut home = ManagedHome::prepare(&manifest, &gate, &volume, origin.clone()).unwrap();
    home.acquire(&manifest, &gate).unwrap();
    let path = run.path().join(NAME);
    let bytes = fs::read(&path).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let wrong_origin = EngineOrigin::new([8; 32], "fixture-engine".into()).unwrap();
    assert!(
        home.finish_without_dispatch(&manifest, &gate, &wrong_origin)
            .is_err()
    );
    for (field, value) in [
        ("/marker/exclusive", serde_json::json!(false)),
        ("/marker/claim", serde_json::json!("a".repeat(64))),
        ("/marker/volume", serde_json::json!("other-home")),
        ("/marker/root", serde_json::json!("/different-root")),
        ("/run_id", serde_json::json!("other-run")),
        ("/origin", serde_json::to_value(&wrong_origin).unwrap()),
    ] {
        let mut changed = record.clone();
        *changed.pointer_mut(field).unwrap() = value;
        let changed: Record = serde_json::from_value(changed).unwrap();
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(
            home.finish_without_dispatch(&manifest, &gate, &origin)
                .is_err(),
            "{field}"
        );
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"c".repeat(64), false).is_err()
        );
    }
    fs::remove_file(&path).unwrap();
    assert!(
        home.finish_without_dispatch(&manifest, &gate, &origin)
            .is_err()
    );
    fs::write(&path, &bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    home.finish_without_dispatch(&manifest, &gate, &origin)
        .unwrap();
    assert_eq!(Record::load(&manifest).unwrap().phase, Phase::Complete);
}

#[test]
fn active_managed_home_retries_exact_marker_deletion_after_sync_failure() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let account = tempfile::tempdir().unwrap();
    let gate = TransitionGate::active_fixture(&account.path().canonicalize().unwrap()).unwrap();
    let run = tempfile::tempdir().unwrap();
    fs::set_permissions(run.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let volume = VolumeName::new("pi-home").unwrap();
    let origin = EngineOrigin::new([7; 32], "fixture-engine".into()).unwrap();
    let manifest = ResourceManifest::open(run.path(), "run-1").unwrap();
    let mut home = ManagedHome::prepare(&manifest, &gate, &volume, origin.clone()).unwrap();
    home.acquire(&manifest, &gate).unwrap();
    let reference = home.record.marker.clone();
    ActivePlainHomeUse::fail_next_finish_sync();
    assert!(
        home.finish_without_dispatch(&manifest, &gate, &origin)
            .is_err()
    );
    assert_eq!(
        Record::load(&manifest).unwrap().phase,
        Phase::ConsumersClosed
    );
    assert!(home.lease.is_none());
    let shared =
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"b".repeat(64), false).unwrap();
    assert!(
        home.finish_without_dispatch(&manifest, &gate, &origin)
            .is_err(),
        "cannot confirm the original marker deletion while the new shared lock is held"
    );
    shared.finish().unwrap();
    home.finish_without_dispatch(&manifest, &gate, &origin)
        .unwrap();
    let complete = Record::load(&manifest).unwrap();
    assert_eq!(complete.phase, Phase::Complete);
    assert_eq!(complete.marker, reference);
}

#[test]
fn active_managed_home_existing_receipt_forbids_initializing_a_missing_manifest() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let account = tempfile::tempdir().unwrap();
    let gate = TransitionGate::active_fixture(&account.path().canonicalize().unwrap()).unwrap();
    let run = tempfile::tempdir().unwrap();
    fs::set_permissions(run.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let volume = VolumeName::new("pi-home").unwrap();
    let origin = EngineOrigin::new([7; 32], "fixture-engine".into()).unwrap();
    let manifest = ResourceManifest::open(run.path(), "run-1").unwrap();
    let mut home = ManagedHome::prepare(&manifest, &gate, &volume, origin).unwrap();
    home.acquire(&manifest, &gate).unwrap();
    let reference = fs::read(run.path().join(NAME)).unwrap();
    drop(home);
    drop(manifest);
    for path in ["lease", "journal.json", "resources.json"] {
        fs::remove_file(run.path().join(path)).unwrap();
    }
    assert!(ResourceManifest::open(run.path(), "run-1").is_err());
    assert_eq!(fs::read(run.path().join(NAME)).unwrap(), reference);
    for path in ["lease", "journal.json", "resources.json"] {
        assert!(!run.path().join(path).exists());
    }
}

#[test]
fn active_managed_home_retries_only_acknowledged_lifetime_facts() {
    use std::{fs, os::unix::fs::PermissionsExt};
    for phase in [Phase::Held, Phase::ConsumersClosed, Phase::Complete] {
        for after_rename in [false, true] {
            let account = tempfile::tempdir().unwrap();
            let gate =
                TransitionGate::active_fixture(&account.path().canonicalize().unwrap()).unwrap();
            let run = tempfile::tempdir().unwrap();
            fs::set_permissions(run.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let volume = VolumeName::new("pi-home").unwrap();
            let origin = EngineOrigin::new([7; 32], "fixture-engine".into()).unwrap();
            let manifest = ResourceManifest::open(run.path(), "run-1").unwrap();
            let mut home = ManagedHome::prepare(&manifest, &gate, &volume, origin.clone()).unwrap();
            let claim = home.record.claim.clone();
            if phase == Phase::Held {
                PUBLICATION_FAULT.set(Some((phase, after_rename)));
                assert!(home.acquire(&manifest, &gate).is_err());
                assert!(
                    home.acquire(&manifest, &gate).is_err(),
                    "no second acquisition"
                );
            } else {
                home.acquire(&manifest, &gate).unwrap();
                PUBLICATION_FAULT.set(Some((phase, after_rename)));
                assert!(
                    home.finish_without_dispatch(&manifest, &gate, &origin)
                        .is_err()
                );
            }
            assert_eq!(PUBLICATION_FAULT.get(), None);
            assert_eq!(home.pending.as_ref().unwrap().phase, phase);
            let saved = Record::load(&manifest).unwrap();
            assert_eq!(saved.claim, claim);
            assert_eq!(
                saved.phase,
                if after_rename {
                    phase
                } else {
                    home.record.phase
                }
            );
            let reference = home.pending.as_ref().unwrap().marker.clone();
            assert!(reference.is_some());
            // An acknowledged close publication is distinct from marker removal.
            // Once the marker has gone, another shared owner can safely proceed
            // even if this run is still waiting to acknowledge Complete.
            let shared =
                ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"a".repeat(64), false);
            let shared = if phase == Phase::Complete {
                Some(shared.unwrap())
            } else {
                assert!(shared.is_err());
                None
            };
            home.finish_without_dispatch(&manifest, &gate, &origin)
                .unwrap();
            let complete = Record::load(&manifest).unwrap();
            assert_eq!(complete.phase, Phase::Complete);
            assert_eq!(complete.claim, claim);
            assert_eq!(complete.marker, reference);
            if let Some(shared) = shared {
                shared.finish().unwrap();
            } else {
                ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"b".repeat(64), false)
                    .unwrap()
                    .finish()
                    .unwrap();
            }
        }
    }
}

#[test]
fn active_managed_home_refuses_changed_live_marker_before_closure() {
    use sha2::{Digest, Sha256};
    use std::{fs, os::unix::fs::PermissionsExt};
    let account = tempfile::tempdir().unwrap();
    let gate = TransitionGate::active_fixture(&account.path().canonicalize().unwrap()).unwrap();
    let run = tempfile::tempdir().unwrap();
    fs::set_permissions(run.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let volume = VolumeName::new("pi-home").unwrap();
    let origin = EngineOrigin::new([7; 32], "fixture-engine".into()).unwrap();
    let manifest = ResourceManifest::open(run.path(), "run-1").unwrap();
    let mut home = ManagedHome::prepare(&manifest, &gate, &volume, origin.clone()).unwrap();
    home.acquire(&manifest, &gate).unwrap();
    let key: String = Sha256::digest(volume.as_str().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let marker = gate
        .active_home_root()
        .unwrap()
        .join(key)
        .join("uses")
        .join(format!("exclusive-{}", home.record.claim));
    let original = fs::read(&marker).unwrap();
    // Retain its inode and size, but no longer the recorded marker contents.
    fs::write(&marker, vec![b'x'; original.len()]).unwrap();
    assert!(
        home.finish_without_dispatch(&manifest, &gate, &origin)
            .is_err()
    );
    assert!(marker.is_file());
    assert_eq!(Record::load(&manifest).unwrap().phase, Phase::Held);
    fs::write(&marker, original).unwrap();
    home.finish_without_dispatch(&manifest, &gate, &origin)
        .unwrap();
    assert!(!marker.exists());
}

#[test]
fn active_managed_home_associates_exclusive_account_marker_before_work() {
    let account = tempfile::tempdir().unwrap();
    let account_path = account.path().canonicalize().unwrap();
    let gate = TransitionGate::active_fixture(&account_path).unwrap();
    let run = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(run.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let manifest = ResourceManifest::open(run.path(), "run-1").unwrap();
    let volume = VolumeName::new("pi-home").unwrap();
    let origin = EngineOrigin::new([7; 32], "fixture-engine".into()).unwrap();
    let mut home = ManagedHome::prepare(&manifest, &gate, &volume, origin).unwrap();
    let path = run.path().join("managed-home-v1.json");
    let prepared: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(prepared["phase"], "prepared");
    assert_eq!(prepared["run_id"], "run-1");
    assert_eq!(prepared["volume"], volume.as_str());
    let claim = prepared["claim"].as_str().unwrap().to_owned();
    assert!(super::full_id(&claim));
    assert!(prepared.get("marker").is_none());
    home.acquire(&manifest, &gate).unwrap();
    let held: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(held["phase"], "held");
    assert_eq!(held["claim"], claim);
    assert_eq!(held["marker"]["exclusive"], true);
    assert_eq!(held["marker"]["claim"], claim);
    assert_eq!(
        held["marker"]["root"],
        gate.active_home_root().unwrap().to_str().unwrap()
    );
    assert_eq!(held["marker"]["volume"], volume.as_str());
    assert_eq!(held["marker"]["identities"].as_array().unwrap().len(), 5);
    let other = TransitionGate::reopen_active_fixture(&account_path).unwrap();
    assert!(
        ActivePlainHomeUse::acquire_in_account(&other, &volume, &"a".repeat(64), false).is_err()
    );
    let disjoint = VolumeName::new("other-home").unwrap();
    ActivePlainHomeUse::acquire_in_account(&other, &disjoint, &"b".repeat(64), false)
        .unwrap()
        .finish()
        .unwrap();
    drop(home);
    assert!(
        ActivePlainHomeUse::acquire_in_account(&other, &volume, &"c".repeat(64), false).is_err()
    );
    assert!(manifest.records().is_empty());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap(),
        held
    );
}
