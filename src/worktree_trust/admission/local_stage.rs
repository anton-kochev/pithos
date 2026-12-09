//! Local App staging reservations share the bind-admission lock and inventory,
//! not the container creation or removal protocol.

use super::{
    AdmissionTxn, ControlSnapshot, Identity, MAX_CONTROLS, MAX_USE_BYTES, OwnerLease,
    SettlementError, SettlementOutcome, Store, cleanup_receipt, full_hex_id, private_child,
    refused, sync_receipt, uses,
};
use crate::worktree_trust::{
    c_name, check_directory, disjoint, owned_child, read_record_bounded, same_file, stat_at,
    sync_directory_entry, trusted_directory, unlink_at, verify_directory,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

const PREPARED: &[u8] = b"app-stage-prepared-v1\n";
const OPEN: &[u8] = b"app-stage-open-v1\n";
#[cfg(test)]
const CLIENT_OPEN: &[u8] = b"app-stage-client-open-v1\n";
const NOT_CREATED: &[u8] = b"app-stage-not-created-v1\n";
const CLEANED: &[u8] = b"app-stage-cleaned-v1\n";

#[cfg(test)]
thread_local! {
    static BEFORE_MKDIR: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_fixture_stage_mkdir(hook: impl FnOnce() + 'static) {
    BEFORE_MKDIR.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Kind {
    #[serde(rename = "app-stage-v1")]
    AppStage,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LocalControlRecord {
    version: u8,
    kind: Kind,
    claim: String,
    stage_root: ControlSnapshot,
    controls: Vec<ControlSnapshot>,
}

impl LocalControlRecord {
    fn capture(claim: String, root: &Path, controls: &[PathBuf]) -> io::Result<Self> {
        let names: BTreeSet<_> = controls.iter().collect();
        if names.is_empty() || names.len() >= MAX_CONTROLS {
            return Err(refused("expected bounded local stage controls"));
        }
        let record = Self {
            version: 3,
            kind: Kind::AppStage,
            claim,
            stage_root: ControlSnapshot::capture(root)?,
            controls: names
                .into_iter()
                .map(|path| ControlSnapshot::capture(path))
                .collect::<io::Result<_>>()?,
        };
        record.validate(&record.claim)?;
        record.verify_current()?;
        Ok(record)
    }

    fn validate(&self, claim: &str) -> io::Result<()> {
        if self.version != 3
            || self.claim != claim
            || !full_hex_id(claim.as_bytes())
            || self.controls.is_empty()
            || self.controls.len() >= MAX_CONTROLS
            || self.stage_root.named != self.stage_root.resolved
            || self.stage_root.named.missing != 0
        {
            return Err(refused("invalid local stage intent"));
        }
        self.stage_root.valid()?;
        let mut previous: Option<&Path> = None;
        for control in &self.controls {
            control.valid()?;
            let path = control.named.path.as_path();
            if path == self.stage_root.named.path || previous.is_some_and(|old| old >= path) {
                return Err(refused("noncanonical local stage controls"));
            }
            previous = Some(path);
        }
        Ok(())
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_USE_BYTES {
            return Err(refused("local stage intent too large"));
        }
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8], claim: &str) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        record.validate(claim)?;
        if record.encode()? != bytes {
            return Err(refused("noncanonical local stage intent"));
        }
        Ok(record)
    }

    pub(super) fn controls(&self) -> impl Iterator<Item = &ControlSnapshot> {
        std::iter::once(&self.stage_root).chain(&self.controls)
    }

    fn verify_current(&self) -> io::Result<()> {
        for saved in self.controls() {
            if ControlSnapshot::capture(&saved.named.path)? != *saved {
                return Err(refused("local stage control identity changed"));
            }
        }
        Ok(())
    }
}

impl AdmissionTxn {
    /// Reserve the actual existing private staging root and selected controls
    /// before staging. No Docker selection observation or bind is authorized.
    #[allow(dead_code)]
    pub(crate) fn reserve_local_app_stage(
        self,
        root: &Path,
        controls: &[PathBuf],
    ) -> io::Result<LocalStageOwner> {
        if !self.active {
            return Err(refused("local stage requires active admission"));
        }
        disjoint(&self.protected_root, root)?;
        let pinned_root = trusted_directory(root, true)?;
        let (uses, receipts, claim) = self.reserve_names()?;
        let record = LocalControlRecord::capture(claim, root, controls)?;
        self.check_reservation(&uses, None, Some(&record.stage_root), &record.controls)?;
        let contents = record.encode()?;
        record.verify_current()?;
        verify_directory(root, &pinned_root, true)?;
        self.store.verify()?;
        receipts.publish(&record.claim, PREPARED)?;
        uses.publish(&record.claim, &contents)?;
        let lease = OwnerLease::lock(&uses, &record.claim)?;
        let stage_name = format!("pithos-image-{}", record.claim);
        let owner = LocalStageOwner {
            store_path: self.store.path.clone(),
            store_identity: Identity::from_metadata(&self.store.dir.metadata()?)?,
            record,
            lease,
            root: pinned_root,
            stage_path: root.join(&stage_name),
            stage_name,
            state: StageState::Reserved,
            #[cfg(test)]
            client: FixtureClientBarrier::NotAttempted,
            terminal_attempted: false,
            terminal_published: false,
            marker_unlinked: false,
            settled: None,
        };
        owner.verify_marker(&uses)?;
        if read_record_bounded(&receipts.dir, owner.claim(), true, 64)? != PREPARED {
            return Err(refused("local stage preparation receipt changed"));
        }
        Ok(owner)
    }
}

enum StageState {
    Reserved,
    Opening,
    Created(File),
    Removing,
    Removed,
    Cleaned,
}

// The next increment will associate this barrier with an actual finite
// fixture client. There is deliberately no production dispatch path yet.
#[cfg(test)]
#[derive(Clone, Copy)]
enum FixtureClientBarrier {
    NotAttempted,
    Attempted,
    Open,
    Called,
    Reaped,
    NoDispatch(&'static [u8]),
}

/// A fresh local stage reservation. Dropping it unlocks the owner but never
/// settles the outstanding controls. Container recovery cannot adopt it.
#[must_use = "retain the reservation through explicit local settlement"]
#[allow(dead_code)]
pub(crate) struct LocalStageOwner {
    store_path: PathBuf,
    store_identity: Identity,
    record: LocalControlRecord,
    lease: OwnerLease,
    root: File,
    stage_name: String,
    stage_path: PathBuf,
    state: StageState,
    #[cfg(test)]
    client: FixtureClientBarrier,
    terminal_attempted: bool,
    terminal_published: bool,
    marker_unlinked: bool,
    settled: Option<SettlementOutcome>,
}

#[allow(dead_code)]
impl LocalStageOwner {
    pub(crate) fn claim(&self) -> &str {
        &self.record.claim
    }

    fn transaction(&self) -> io::Result<AdmissionTxn> {
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        if Identity::from_metadata(&txn.store.dir.metadata()?)? != self.store_identity {
            return Err(refused("local stage registry identity changed"));
        }
        Ok(txn)
    }

    fn verify_marker(&self, uses: &Store) -> io::Result<()> {
        let claim = self.claim();
        if self.marker_unlinked {
            return match stat_at(&uses.dir, claim) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
                Ok(_) => Err(refused("removed local stage marker reappeared")),
            };
        }
        let bytes = read_record_bounded(&uses.dir, claim, true, MAX_USE_BYTES)?;
        if LocalControlRecord::decode(&bytes, claim)? != self.record
            || !same_file(&self.lease.0, &OwnerLease::open(uses, claim)?)?
        {
            return Err(refused("local stage owner identity changed"));
        }
        Ok(())
    }

    fn verify_root(&self) -> io::Result<()> {
        let saved = &self.record.stage_root;
        verify_directory(&saved.named.path, &self.root, true)?;
        if ControlSnapshot::capture(&saved.named.path)? != *saved {
            return Err(refused("local staging root identity changed"));
        }
        Ok(())
    }

    fn verify_receipt(&self, txn: &AdmissionTxn, expected: &[u8]) -> io::Result<Store> {
        let uses = uses(&txn.store, false)?
            .ok_or_else(|| refused("local stage intent directory missing"))?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("local stage receipts missing"))?;
        self.verify_marker(&uses)?;
        if read_record_bounded(&receipts.dir, self.claim(), true, 64)? != expected {
            return Err(refused("local stage receipt changed"));
        }
        Ok(receipts)
    }

    fn check_reserved(&self, txn: &AdmissionTxn) -> io::Result<Store> {
        if !matches!(self.state, StageState::Reserved)
            || self.terminal_attempted
            || self.marker_unlinked
        {
            return Err(refused("local stage creation no longer available"));
        }
        let receipts = self.verify_receipt(txn, PREPARED)?;
        self.verify_root()?;
        self.record.verify_current()?;
        Ok(receipts)
    }

    pub(crate) fn verify_reserved(&self) -> io::Result<()> {
        self.check_reserved(&self.transaction()?)?;
        Ok(())
    }

    /// Authorize exactly one private directory creation. Failed or uncertain
    /// creation cannot be retried by selecting another directory name.
    pub(crate) fn create_stage_dir(&mut self) -> io::Result<&Path> {
        let txn = self.transaction()?;
        let receipts = self.check_reserved(&txn)?;
        self.state = StageState::Opening;
        receipts.replace_state(self.claim(), OPEN)?;
        drop(txn);
        #[cfg(test)]
        if let Some(hook) = BEFORE_MKDIR.take() {
            hook();
        }
        self.verify_root()?;
        self.record.verify_current()?;
        let name = c_name(&self.stage_name)?;
        // SAFETY: pinned directory descriptor and a live NUL-terminated name.
        // Unlike state-directory provisioning, AlreadyExists is not success.
        if unsafe { libc::mkdirat(self.root.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let child = owned_child(&self.root, &self.stage_name)?;
        check_directory(&child, true, true)?;
        self.state = StageState::Created(child);
        self.verify_stage_identity()?;
        sync_directory_entry(&self.root)?;
        Ok(&self.stage_path)
    }

    fn verify_stage_identity(&self) -> io::Result<()> {
        let StageState::Created(child) = &self.state else {
            return Err(refused("local stage creation not confirmed"));
        };
        self.verify_root()?;
        verify_directory(&self.stage_path, child, true)
    }

    pub(crate) fn verify_stage(&self) -> io::Result<()> {
        #[cfg(test)]
        if !matches!(self.client, FixtureClientBarrier::NotAttempted) {
            return Err(refused("local stage client barrier already attempted"));
        }
        let txn = self.transaction()?;
        self.verify_receipt(&txn, OPEN)?;
        self.record.verify_current()?;
        self.verify_stage_identity()
    }

    #[cfg(test)]
    pub(crate) fn begin_fixture_client(&mut self) -> io::Result<()> {
        if !matches!(self.client, FixtureClientBarrier::NotAttempted)
            || !matches!(self.state, StageState::Created(_))
            || self.terminal_attempted
            || self.marker_unlinked
        {
            return Err(refused("local fixture client dispatch not available"));
        }
        self.client = FixtureClientBarrier::Attempted;
        let txn = self.transaction()?;
        let receipts = self.verify_receipt(&txn, OPEN)?;
        self.record.verify_current()?;
        self.verify_stage_identity()?;
        receipts.replace_state(self.claim(), CLIENT_OPEN)?;
        self.client = FixtureClientBarrier::Open;
        Ok(())
    }

    /// Start authority is still separate from the durable barrier. The
    /// fixture adapter consumes this immediately before its single start.
    #[cfg(test)]
    pub(crate) fn call_fixture_client(&mut self) -> io::Result<()> {
        if !matches!(self.client, FixtureClientBarrier::Open) {
            return Err(refused("local fixture client dispatch not authorized"));
        }
        let txn = self.transaction()?;
        self.verify_receipt(&txn, CLIENT_OPEN)?;
        self.record.verify_current()?;
        self.verify_stage_identity()?;
        self.client = FixtureClientBarrier::Called;
        Ok(())
    }

    // These two closure paths are reserved for the concrete single-consumer
    // generated-client adapter. The adapter retains its exact StartError or
    // Finished report before calling them. They are not production builder
    // closure authority (leader reap does not prove descendant quiescence).
    #[cfg(test)]
    pub(crate) fn finish_fixture_client_no_exec(
        &mut self,
    ) -> Result<SettlementOutcome, SettlementError> {
        if matches!(self.client, FixtureClientBarrier::Called) {
            self.client = FixtureClientBarrier::NoDispatch(CLIENT_OPEN);
        }
        if !matches!(self.client, FixtureClientBarrier::NoDispatch(_)) {
            return Err(refused("fixture client no-start not confirmed").into());
        }
        let result = self.finish_fixture_no_dispatch_inner();
        self.classify_settlement(result)
    }

    #[cfg(test)]
    pub(crate) fn finish_fixture_client_reaped(
        &mut self,
    ) -> Result<SettlementOutcome, SettlementError> {
        if matches!(self.client, FixtureClientBarrier::Called) {
            self.client = FixtureClientBarrier::Reaped;
        }
        if !matches!(self.client, FixtureClientBarrier::Reaped) {
            return Err(refused("fixture client reap not confirmed").into());
        }
        let result = self.finish_cleaned_inner(CLIENT_OPEN);
        self.classify_settlement(result)
    }

    // Before Supervisor::start only. An attempted call is never inferred to
    // be absent from an empty supervisor or from a dropped local owner.
    #[cfg(test)]
    pub(crate) fn finish_fixture_without_client(
        &mut self,
    ) -> Result<SettlementOutcome, SettlementError> {
        let result = self.finish_fixture_no_dispatch_inner();
        self.classify_settlement(result)
    }

    #[cfg(test)]
    fn finish_fixture_no_dispatch_inner(&mut self) -> io::Result<SettlementOutcome> {
        let prior = match self.client {
            FixtureClientBarrier::NoDispatch(prior) => prior,
            FixtureClientBarrier::NotAttempted
            | FixtureClientBarrier::Called
            | FixtureClientBarrier::Reaped => {
                return Err(refused("fixture client no-dispatch evidence unavailable"));
            }
            FixtureClientBarrier::Attempted | FixtureClientBarrier::Open => {
                let txn = self.transaction()?;
                let uses = uses(&txn.store, false)?
                    .ok_or_else(|| refused("local stage intent directory missing"))?;
                let receipts = private_child(&uses, "receipts", false)?
                    .ok_or_else(|| refused("local stage receipts missing"))?;
                self.verify_marker(&uses)?;
                let state = read_record_bounded(&receipts.dir, self.claim(), true, 64)?;
                let prior = if state == CLIENT_OPEN {
                    CLIENT_OPEN
                } else if state == OPEN && matches!(self.client, FixtureClientBarrier::Attempted) {
                    OPEN
                } else {
                    return Err(refused("local fixture client receipt changed"));
                };
                sync_receipt(&receipts, self.claim())?;
                self.client = FixtureClientBarrier::NoDispatch(prior);
                prior
            }
        };
        self.finish_cleaned_inner(prior)
    }

    fn verify_removed_child(&self) -> io::Result<()> {
        self.verify_root()?;
        match stat_at(&self.root, &self.stage_name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(refused("local stage still exists")),
        }
    }

    /// In this no-client staging phase the only consumer was this host owner.
    /// Keep the claim until positive removal and a root directory sync. A
    /// missing directory or a dropped owner cannot supply that evidence.
    pub(crate) fn finish_cleaned_stage(&mut self) -> Result<SettlementOutcome, SettlementError> {
        #[cfg(test)]
        if !matches!(self.client, FixtureClientBarrier::NotAttempted) {
            return Err(refused("local client closure not confirmed").into());
        }
        let result = self.finish_cleaned_inner(OPEN);
        self.classify_settlement(result)
    }

    fn finish_cleaned_inner(&mut self, prior: &[u8]) -> io::Result<SettlementOutcome> {
        if matches!(self.state, StageState::Created(_)) {
            let txn = self.transaction()?;
            self.verify_receipt(&txn, prior)?;
            self.verify_stage_identity()?;
            drop(txn);
            // The durable control record remains published after releasing
            // the short transaction. Do not follow symlinks in the tree.
            self.verify_stage_identity()?;
            let pinned = std::mem::replace(&mut self.state, StageState::Removing);
            fs::remove_dir_all(&self.stage_path)?;
            self.state = StageState::Removed;
            drop(pinned);
        }
        if matches!(self.state, StageState::Removed) {
            self.verify_removed_child()?;
            sync_directory_entry(&self.root)?;
            self.verify_removed_child()?;
            self.state = StageState::Cleaned;
        }
        if !matches!(self.state, StageState::Cleaned) {
            return Err(refused("exact local stage cleanup not confirmed"));
        }
        self.finish_terminal(prior, CLEANED)
    }

    /// Record positive no-creation evidence, never infer it from absence.
    pub(crate) fn finish_without_stage(&mut self) -> Result<SettlementOutcome, SettlementError> {
        if !matches!(self.state, StageState::Reserved) {
            return Err(refused("local stage creation may have begun").into());
        }
        let result = self.finish_terminal(PREPARED, NOT_CREATED);
        self.classify_settlement(result)
    }

    pub(crate) fn finish_staging(&mut self) -> Result<SettlementOutcome, SettlementError> {
        if matches!(self.state, StageState::Reserved) {
            self.finish_without_stage()
        } else {
            self.finish_cleaned_stage()
        }
    }

    fn classify_settlement(
        &self,
        result: io::Result<SettlementOutcome>,
    ) -> Result<SettlementOutcome, SettlementError> {
        match result {
            Err(error) if self.marker_unlinked => Err(SettlementError::DeletionUncertain(error)),
            Err(error) => Err(SettlementError::NotConfirmed(error)),
            Ok(result) => Ok(result),
        }
    }

    fn finish_terminal(&mut self, prior: &[u8], terminal: &[u8]) -> io::Result<SettlementOutcome> {
        if let Some(outcome) = self.settled {
            return Ok(outcome);
        }
        let txn = self.transaction()?;
        let uses = uses(&txn.store, false)?
            .ok_or_else(|| refused("local stage intent directory missing"))?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("local stage receipts missing"))?;
        self.verify_marker(&uses)?;
        let claim = self.record.claim.clone();
        match read_record_bounded(&receipts.dir, &claim, true, 64)? {
            state if state == prior && !self.marker_unlinked && !self.terminal_published => {
                self.terminal_attempted = true;
                receipts.replace_state(&claim, terminal)?;
            }
            state if state == terminal && self.terminal_attempted => {
                sync_receipt(&receipts, &claim)?;
            }
            _ => {
                return Err(refused(
                    "local stage closure evidence disagrees with receipt",
                ));
            }
        }
        self.terminal_published = true;
        if !self.marker_unlinked {
            unlink_at(&uses.dir, &claim)?;
            self.marker_unlinked = true;
        }
        uses.sync_updates()?;
        let outcome = cleanup_receipt(&receipts, &claim);
        self.settled = Some(outcome);
        Ok(outcome)
    }
}

#[cfg(test)]
#[test]
fn local_app_stage_record_is_distinct_and_canonical() {
    use super::{EngineOrigin, HostBind, UseRecord};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let stage = root.join("stage");
    fs::create_dir(&stage).unwrap();
    let config = root.join("config.json");
    let claim = "1".repeat(64);
    let record = LocalControlRecord::capture(claim.clone(), &stage, &[config]).unwrap();
    let bytes = record.encode().unwrap();
    assert_eq!(LocalControlRecord::decode(&bytes, &claim).unwrap(), record);
    assert!(LocalControlRecord::decode(&bytes, &"2".repeat(64)).is_err());
    assert!(UseRecord::decode(&bytes, &claim).is_err());
    let mut noncanonical = bytes.clone();
    noncanonical.push(b'\n');
    assert!(LocalControlRecord::decode(&noncanonical, &claim).is_err());
    for mode in [
        "version",
        "kind",
        "extra",
        "empty",
        "missing-root",
        "duplicate",
        "invalid-route",
    ] {
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        match mode {
            "version" => value["version"] = 2.into(),
            "kind" => value["kind"] = "unknown".into(),
            "extra" => value["origin"] = serde_json::Value::Null,
            "empty" => value["controls"] = serde_json::json!([]),
            "missing-root" => {
                value.as_object_mut().unwrap().remove("stage_root");
            }
            "duplicate" => {
                let control = value["controls"][0].clone();
                value["controls"].as_array_mut().unwrap().push(control);
            }
            "invalid-route" => value["stage_root"]["named"]["missing"] = 1.into(),
            _ => unreachable!(),
        }
        // Check the typed validation independently of JSON field ordering.
        if let Ok(parsed) = serde_json::from_value::<LocalControlRecord>(value.clone()) {
            assert!(parsed.validate(&claim).is_err(), "{mode}");
        }
        assert!(
            LocalControlRecord::decode(&serde_json::to_vec(&value).unwrap(), &claim).is_err(),
            "{mode}"
        );
    }
    let origin = EngineOrigin::new([7; 32], "fixture-daemon".into()).unwrap();
    for binds in [vec![HostBind::same_path(&root)], vec![]] {
        let mount =
            UseRecord::capture(claim.clone(), Some(origin.clone()), &binds, None, true, &[])
                .unwrap();
        let encoded = mount.encode().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(value["version"], 2);
        assert!(value.get("kind").is_none() && value.get("stage_root").is_none());
        assert_eq!(UseRecord::decode(&encoded, &claim).unwrap(), mount);
        assert!(LocalControlRecord::decode(&encoded, &claim).is_err());
    }
    for local in [PREPARED, OPEN, CLIENT_OPEN, NOT_CREATED, CLEANED] {
        assert_ne!(local, super::PREPARED);
        assert_ne!(local, super::CREATING);
        assert!(!full_hex_id(local));
    }
}
