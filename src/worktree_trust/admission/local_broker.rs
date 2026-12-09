//! Early broker control reservations use the account's existing admission
//! inventory. They do not describe container mounts or App stage ownership.
use super::{ControlSnapshot, MAX_CONTROLS, MAX_USE_BYTES, full_hex_id, refused};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Kind {
    #[serde(rename = "broker-controls-v1")]
    BrokerControls,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BrokerControlRecord {
    version: u8,
    kind: Kind,
    claim: String,
    controls: Vec<ControlSnapshot>,
}
impl BrokerControlRecord {
    #[cfg(test)]
    fn capture(claim: String, controls: &[std::path::PathBuf]) -> io::Result<Self> {
        let names = controls.iter().collect::<std::collections::BTreeSet<_>>();
        if names.is_empty() || names.len() > MAX_CONTROLS {
            return Err(refused("expected bounded broker controls"));
        }
        let record = Self {
            version: 4,
            kind: Kind::BrokerControls,
            claim,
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
        if self.version != 4
            || self.claim != claim
            || !full_hex_id(claim.as_bytes())
            || self.controls.is_empty()
            || self.controls.len() > MAX_CONTROLS
        {
            return Err(refused("invalid broker control intent"));
        }
        let mut previous: Option<&Path> = None;
        for control in &self.controls {
            control.valid()?;
            let path = control.named.path.as_path();
            if previous.is_some_and(|old| old >= path) {
                return Err(refused("noncanonical broker controls"));
            }
            previous = Some(path);
        }
        Ok(())
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_USE_BYTES {
            return Err(refused("broker control intent too large"));
        }
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8], claim: &str) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        record.validate(claim)?;
        if record.encode()? != bytes {
            return Err(refused("noncanonical broker control intent"));
        }
        Ok(record)
    }

    pub(super) fn controls(&self) -> impl Iterator<Item = &ControlSnapshot> {
        self.controls.iter()
    }

    #[cfg(test)]
    fn verify_current(&self) -> io::Result<()> {
        for saved in self.controls() {
            if ControlSnapshot::capture(&saved.named.path)? != *saved {
                return Err(refused("broker control identity changed"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn broker_local_controls_record_is_canonical_and_not_a_mount_or_stage() {
    use super::{UseRecord, local_stage::LocalControlRecord};
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let claim = "1".repeat(64);
    let first = root.join("a");
    let second = root.join("b");
    let record =
        BrokerControlRecord::capture(claim.clone(), &[second.clone(), first.clone(), second])
            .unwrap();
    let bytes = record.encode().unwrap();
    assert_eq!(BrokerControlRecord::decode(&bytes, &claim).unwrap(), record);
    assert!(UseRecord::decode(&bytes, &claim).is_err());
    assert!(LocalControlRecord::decode(&bytes, &claim).is_err());
    assert!(BrokerControlRecord::decode(&bytes, &"2".repeat(64)).is_err());
    for variation in [
        "version",
        "kind",
        "extra",
        "empty",
        "duplicate",
        "order",
        "missing",
    ] {
        let mut altered: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        match variation {
            "version" => altered["version"] = 3.into(),
            "kind" => altered["kind"] = "app-stage-v1".into(),
            "extra" => altered["origin"] = serde_json::Value::Null,
            "empty" => altered["controls"] = serde_json::json!([]),
            "duplicate" => altered["controls"][1] = altered["controls"][0].clone(),
            "order" => altered["controls"].as_array_mut().unwrap().swap(0, 1),
            "missing" => altered["controls"][0]["named"]["missing"] = 999.into(),
            _ => unreachable!(),
        }
        match serde_json::from_value::<BrokerControlRecord>(altered) {
            Ok(typed) => assert!(
                BrokerControlRecord::decode(&typed.encode().unwrap(), &claim).is_err(),
                "{variation}"
            ),
            Err(_) => assert!(matches!(variation, "kind" | "extra"), "{variation}"),
        }
    }
    let mut noncanonical = bytes;
    noncanonical.push(b'\n');
    assert!(BrokerControlRecord::decode(&noncanonical, &claim).is_err());
}

#[cfg(test)]
pub(crate) use fixture::BrokerControlOwner;

// The generated provisioning lane owns only local broker state creation.
// It has no discovery, container or process-dispatch authority.
#[cfg(test)]
mod fixture {
    use super::super::{
        AdmissionTxn, Identity, OwnerLease, SettlementError, SettlementOutcome, Store,
        cleanup_receipt, private_child, sync_receipt, uses,
    };
    use super::*;
    use crate::worktree_trust::{
        disjoint, open_at, read_record_bounded, same_file, stat_at, transition::TransitionGate,
        trusted_directory, unlink_at, verify_directory,
    };
    use std::{fs::File, path::PathBuf};

    const PREPARED: &[u8] = b"broker-controls-prepared-v1\n";
    const OPEN: &[u8] = b"broker-controls-open-v1\n";
    const NOT_USED: &[u8] = b"broker-controls-not-used-v1\n";
    const CLOSED: &[u8] = b"broker-controls-closed-v1\n";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Prepared,
        OpenAttempted,
        Open,
        Provisioned,
        DiscoveryAttempted,
        DiscoveryOpen,
        DiscoveryValidating,
        Discovered,
        ProjectionAttempted,
        Materialized,
        MaterializedClosing,
        ClientAttempted,
        ClientArmed,
        RuntimeEntryAttempted,
        RuntimeEntryPrepared,
        ClientNoDispatchClosing,
        NoUseClosing,
        ProvisionClosing,
        DiscoveryClosing,
    }

    struct StatePlan {
        stable: Vec<PathBuf>,
        runs: PathBuf,
        manifests: PathBuf,
        config: Option<PathBuf>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ClientPublication {
        NotAttempted,
        Attempted,
        Published,
    }

    struct ClientBarrier {
        receipt: Vec<u8>,
        publication: ClientPublication,
        closing_prior: Option<Vec<u8>>,
    }

    struct GeneratedConfigAttempt {
        before: ControlSnapshot,
        bytes: Vec<u8>,
    }

    struct GeneratedConfigFile {
        path: PathBuf,
        file: File,
        bytes: Vec<u8>,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DirectoryKind {
        Stable,
        Run,
        Manifest,
    }

    struct DirectoryAttempt {
        kind: DirectoryKind,
        before: ControlSnapshot,
    }

    impl StatePlan {
        fn next(&self, directories: &[(PathBuf, File)], path: &Path) -> Option<DirectoryKind> {
            let count = directories.len();
            if let Some(next) = self.stable.get(count) {
                return (next == path).then_some(DirectoryKind::Stable);
            }
            if count == self.stable.len() {
                return (path.parent() == Some(self.runs.as_path())
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.len() == 32
                                && name.bytes().all(|byte| {
                                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                                })
                        }))
                .then_some(DirectoryKind::Run);
            }
            if count == self.stable.len() + 1 {
                let run = &directories.last()?.0;
                return (path.parent() == Some(self.manifests.as_path())
                    && path.file_name() == run.file_name())
                .then_some(DirectoryKind::Manifest);
            }
            None
        }
    }

    #[must_use = "retain the broker control reservation through explicit settlement"]
    pub(crate) struct BrokerControlOwner {
        store_path: PathBuf,
        store_identity: Identity,
        record: BrokerControlRecord,
        expected: Vec<ControlSnapshot>,
        phase: Phase,
        plan: Option<StatePlan>,
        directories: Vec<(PathBuf, File)>,
        pending_directory: Option<DirectoryAttempt>,
        discovery_controls: Option<Vec<PathBuf>>,
        materialized: Option<Box<BrokerControlOwner>>,
        pending_config: Option<GeneratedConfigAttempt>,
        generated_config: Option<GeneratedConfigFile>,
        client_barrier: Option<ClientBarrier>,
        lease: OwnerLease,
        terminal_attempted: bool,
        terminal_published: bool,
        marker_unlinked: bool,
        settled: Option<SettlementOutcome>,
    }

    #[test]
    fn broker_local_controls_require_fresh_exclusive_run_children() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let account = root.join("account");
        let broker = root.join("broker");
        let runs = broker.join("runs");
        let manifests = broker.join("manifest");
        let run = runs.join("01".repeat(16));
        use std::os::unix::fs::DirBuilderExt;
        for path in [&account, &broker, &runs, &manifests, &run] {
            std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let stable = [broker, runs.clone(), manifests.clone()];
        let mut owner = AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_broker_controls(&stable)
            .unwrap();
        owner
            .begin_provision(&gate, &stable, &runs, &manifests, None)
            .unwrap();
        for path in &stable {
            owner.authorize_directory(&gate, path).unwrap();
            owner.acknowledge_existing_directory(&gate, path).unwrap();
        }
        owner.authorize_directory(&gate, &run).unwrap();
        assert!(
            owner.acknowledge_existing_directory(&gate, &run).is_err(),
            "exclusive run creation cannot acknowledge an existing directory"
        );
        assert!(owner.finish_provision_only().is_err());
    }

    #[test]
    fn broker_local_controls_authorizes_only_matching_manifest_after_run() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let account = root.join("account");
        let broker = root.join("broker");
        let runs = broker.join("runs");
        let manifests = broker.join("manifest");
        let run = runs.join("01".repeat(16));
        let manifest = manifests.join("01".repeat(16));
        use std::os::unix::fs::DirBuilderExt;
        let mkdir = |path: &Path| std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        for path in [&account, &broker, &runs, &manifests] {
            mkdir(path);
        }
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let stable = [broker, runs.clone(), manifests.clone()];
        let mut owner = AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_broker_controls(&stable)
            .unwrap();
        owner
            .begin_provision(&gate, &stable, &runs, &manifests, None)
            .unwrap();
        assert!(owner.authorize_directory(&gate, &runs).is_err());
        assert!(owner.authorize_directory(&gate, &run).is_err());
        for path in &stable {
            owner.authorize_directory(&gate, path).unwrap();
            owner.acknowledge_existing_directory(&gate, path).unwrap();
        }
        assert!(owner.authorize_directory(&gate, &manifest).is_err());
        owner.authorize_directory(&gate, &run).unwrap();
        mkdir(&run);
        owner.acknowledge_directory(&gate, &run).unwrap();
        assert!(
            owner
                .authorize_directory(&gate, &runs.join("02".repeat(16)))
                .is_err()
        );
        assert!(
            owner
                .authorize_directory(&gate, &manifests.join("02".repeat(16)))
                .is_err()
        );
        assert!(owner.acknowledge_collision(&gate, &run).is_err());
        assert!(owner.mark_provisioned(&gate, &run, &manifest).is_err());
        assert!(owner.finish_provision_only().is_err());
        owner.authorize_directory(&gate, &manifest).unwrap();
        mkdir(&manifest);
        owner.acknowledge_directory(&gate, &manifest).unwrap();
        assert!(
            owner.finish_provision_only().is_err(),
            "directory acknowledgment is not completed state provisioning"
        );
    }

    #[test]
    fn broker_local_controls_client_barrier_requires_final_acknowledgement() {
        use crate::broker::state::{HostRunState, HostStateLayout};
        use std::os::unix::fs::DirBuilderExt;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let account = root.join("account");
        let home = root.join("home");
        let workspace = root.join("project");
        for path in [&account, &home, &workspace] {
            std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let layout = HostStateLayout::for_home(&home);
        let mut owner = AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_broker_controls(&layout.controls())
            .unwrap();
        let state = HostRunState::provision_active(&home, &workspace, &gate, &mut owner).unwrap();
        owner.begin_discovery(&gate).unwrap();
        owner.consume_discovery_validation(&gate).unwrap();
        let required = [state.config.clone(), state.config.join("config.json")];
        owner.bind_discovery_controls(&gate, &required).unwrap();
        owner.mark_discovered(&gate, &required).unwrap();
        owner.publish_materialized(&gate).unwrap();
        let mut checks = 0;
        assert!(
            owner
                .begin_fixed_fixture_barrier(&gate, || {
                    checks += 1;
                    if checks == 2 {
                        Err(refused("fixture final check unavailable"))
                    } else {
                        Ok(())
                    }
                })
                .is_err()
        );
        assert_eq!(checks, 2);
        assert!(owner.phase == Phase::ClientAttempted);
        assert!(owner.client_barrier.as_ref().unwrap().publication == ClientPublication::Published);
        assert!(
            owner
                .begin_fixed_fixture_barrier(&gate, || panic!("attempt cannot replay"))
                .is_err()
        );
        assert!(owner.finish_preparation_only(&gate).is_err());
        // This fixture knows no dispatch was possible. The concrete sealed
        // adapter separately retains any sticky observed selection drift.
        assert_eq!(
            owner.finish_fixture_without_dispatch(&gate).unwrap(),
            SettlementOutcome::Settled
        );
    }

    #[test]
    fn broker_local_controls_cannot_acknowledge_an_unissued_directory_operation() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let account = root.join("account");
        let broker = root.join("broker");
        std::fs::create_dir(&account).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o700)).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let runs = broker.join("runs");
        let manifests = broker.join("manifest");
        let stable = [broker.clone(), runs.clone(), manifests.clone()];
        let mut owner = AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_broker_controls(&stable)
            .unwrap();
        owner
            .begin_provision(&gate, &stable, &runs, &manifests, None)
            .unwrap();
        std::fs::create_dir(&broker).unwrap();
        std::fs::set_permissions(&broker, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            owner.acknowledge_directory(&gate, &broker).is_err(),
            "an existing directory is not proof of this owner's operation"
        );
        assert!(owner.finish_provision_only().is_err());
    }

    // Only the next previously missing canonical ancestor may materialize,
    // with its exact newly pinned identity and unchanged existing ancestors.
    fn materialized(
        old: &ControlSnapshot,
        current: &ControlSnapshot,
        path: &Path,
        identity: &Identity,
    ) -> bool {
        let route = &old.named;
        old.named == old.resolved
            && current.named == current.resolved
            && route.missing > 0
            && route.path.ancestors().nth(route.missing - 1) == Some(path)
            && current.named.missing + 1 == route.missing
            && current.named.identities.first() == Some(identity)
            && current.named.identities.get(1..) == Some(route.identities.as_slice())
    }

    impl AdmissionTxn {
        pub(crate) fn reserve_broker_controls(
            self,
            controls: &[PathBuf],
        ) -> io::Result<BrokerControlOwner> {
            self.reserve_broker_record(|claim| BrokerControlRecord::capture(claim, controls))
        }

        fn reserve_broker_record(
            self,
            make_record: impl FnOnce(String) -> io::Result<BrokerControlRecord>,
        ) -> io::Result<BrokerControlOwner> {
            if !self.active {
                return Err(refused("broker controls require active admission"));
            }
            let (uses, receipts, claim) = self.reserve_names()?;
            let record = make_record(claim.clone())?;
            record.validate(&claim)?;
            for control in record.controls() {
                disjoint(&self.protected_root, &control.named.path)?;
                disjoint(&self.protected_root, &control.resolved.path)?;
            }
            self.check_reservation(&uses, None, None, &record.controls)?;
            let contents = record.encode()?;
            record.verify_current()?;
            self.store.verify()?;
            receipts.publish(&record.claim, PREPARED)?;
            uses.publish(&record.claim, &contents)?;
            let lease = OwnerLease::lock(&uses, &record.claim)?;
            let owner = BrokerControlOwner {
                store_path: self.store.path.clone(),
                store_identity: Identity::from_metadata(&self.store.dir.metadata()?)?,
                expected: record.controls.clone(),
                record,
                phase: Phase::Prepared,
                plan: None,
                directories: Vec::new(),
                pending_directory: None,
                discovery_controls: None,
                materialized: None,
                pending_config: None,
                generated_config: None,
                client_barrier: None,
                lease,
                terminal_attempted: false,
                terminal_published: false,
                marker_unlinked: false,
                settled: None,
            };
            owner.verify_marker(&uses)?;
            if read_record_bounded(&receipts.dir, owner.claim(), true, 64)? != PREPARED {
                return Err(refused("broker control preparation receipt changed"));
            }
            Ok(owner)
        }
    }

    impl BrokerControlOwner {
        pub(crate) fn begin_provision(
            &mut self,
            gate: &TransitionGate,
            stable: &[PathBuf],
            runs: &Path,
            manifests: &Path,
            config: Option<&Path>,
        ) -> io::Result<()> {
            if self.phase != Phase::Prepared
                || self.terminal_attempted
                || self.marker_unlinked
                || stable.is_empty()
                || stable.len() > MAX_CONTROLS
                || stable
                    .iter()
                    .enumerate()
                    .any(|(index, path)| stable[..index].contains(path))
                || runs == manifests
                || config.is_some_and(|directory| {
                    !stable.iter().any(|path| path == directory)
                        || directory == runs
                        || directory == manifests
                })
                || !stable.iter().all(|path| {
                    self.record.controls().any(|control| {
                        control.named.path == *path && control.named == control.resolved
                    })
                })
                || !stable.iter().any(|path| path == runs)
                || !stable.iter().any(|path| path == manifests)
            {
                return Err(refused("broker state provisioning is not authorized"));
            }
            self.verify_gate(gate)?;
            let txn = self.transaction()?;
            let receipts = self.verify_receipt(&txn, PREPARED)?;
            self.verify_expected()?;
            self.phase = Phase::OpenAttempted;
            receipts.replace_state(self.claim(), OPEN)?;
            self.plan = Some(StatePlan {
                stable: stable.to_vec(),
                runs: runs.to_owned(),
                manifests: manifests.to_owned(),
                config: config.map(Path::to_owned),
            });
            self.phase = Phase::Open;
            Ok(())
        }

        fn verify_gate(&self, gate: &TransitionGate) -> io::Result<()> {
            let (store, _) = gate.active_registry()?;
            if store.path != self.store_path
                || Identity::capture(&store.dir)? != self.store_identity
            {
                return Err(refused("broker control account changed"));
            }
            Ok(())
        }

        fn verify_receipt(&self, txn: &AdmissionTxn, expected: &[u8]) -> io::Result<Store> {
            let uses = uses(&txn.store, false)?
                .ok_or_else(|| refused("broker control intent directory missing"))?;
            let receipts = private_child(&uses, "receipts", false)?
                .ok_or_else(|| refused("broker control receipts missing"))?;
            self.verify_marker(&uses)?;
            if read_record_bounded(&receipts.dir, self.claim(), true, expected.len().max(64))?
                != expected
            {
                return Err(refused("broker control receipt changed"));
            }
            Ok(receipts)
        }

        fn verify_open_receipt(&self, gate: &TransitionGate) -> io::Result<()> {
            if self.phase != Phase::Open {
                return Err(refused("broker state preparation is not open"));
            }
            self.verify_gate(gate)?;
            self.verify_receipt(&self.transaction()?, OPEN)?;
            Ok(())
        }

        fn verify_directories(&self) -> io::Result<()> {
            for (path, file) in &self.directories {
                verify_directory(path, file, true)?;
            }
            Ok(())
        }

        fn verify_expected(&self) -> io::Result<()> {
            for expected in &self.expected {
                if ControlSnapshot::capture(&expected.named.path)? != *expected {
                    return Err(refused("broker control identity changed"));
                }
            }
            self.verify_directories()?;
            if let Some(generated) = &self.generated_config {
                self.verify_generated_config(generated)?;
            }
            Ok(())
        }

        fn pinned_directory(&self, path: &Path) -> io::Result<&File> {
            let file = self
                .directories
                .iter()
                .find(|(saved, _)| saved == path)
                .map(|(_, file)| file)
                .ok_or_else(|| refused("broker directory is not acknowledged"))?;
            verify_directory(path, file, true)?;
            Ok(file)
        }

        fn verify_generated_config(&self, generated: &GeneratedConfigFile) -> io::Result<()> {
            let parent = generated
                .path
                .parent()
                .ok_or_else(|| refused("missing generated config parent"))?;
            let directory = self.pinned_directory(parent)?;
            let read = || {
                open_at(
                    directory,
                    "config.json",
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                    0,
                )
            };
            let identity = Identity::capture(&generated.file)?;
            if Identity::capture(&read()?)? != identity
                || read_record_bounded(directory, "config.json", true, generated.bytes.len())?
                    != generated.bytes
                || Identity::capture(&read()?)? != identity
            {
                return Err(refused("generated broker config changed"));
            }
            verify_directory(parent, directory, true)
        }

        pub(crate) fn verify_provision_open(&self, gate: &TransitionGate) -> io::Result<()> {
            self.verify_open_receipt(gate)?;
            self.verify_expected()
        }

        pub(crate) fn authorize_directory(
            &mut self,
            gate: &TransitionGate,
            path: &Path,
        ) -> io::Result<()> {
            self.verify_provision_open(gate)?;
            if self.pending_directory.is_some() {
                return Err(refused("broker directory operation still outstanding"));
            }
            let kind = self
                .plan
                .as_ref()
                .and_then(|plan| plan.next(&self.directories, path))
                .ok_or_else(|| refused("unexpected broker directory operation"))?;
            let before = ControlSnapshot::capture(path)?;
            if before.named != before.resolved || before.named.missing > 1 {
                return Err(refused("broker directory parent is not established"));
            }
            self.pending_directory = Some(DirectoryAttempt { kind, before });
            Ok(())
        }

        pub(crate) fn acknowledge_directory(
            &mut self,
            gate: &TransitionGate,
            path: &Path,
        ) -> io::Result<()> {
            self.acknowledge_directory_result(gate, path, true)
        }

        pub(crate) fn acknowledge_existing_directory(
            &mut self,
            gate: &TransitionGate,
            path: &Path,
        ) -> io::Result<()> {
            self.acknowledge_directory_result(gate, path, false)
        }

        pub(crate) fn acknowledge_collision(
            &mut self,
            gate: &TransitionGate,
            path: &Path,
        ) -> io::Result<()> {
            self.verify_provision_open(gate)?;
            if self.pending_directory.as_ref().is_none_or(|pending| {
                pending.kind != DirectoryKind::Run || pending.before.named.path != path
            }) {
                return Err(refused("unexpected broker directory collision"));
            }
            // The actual exclusive mkdir returned AlreadyExists. Nothing was
            // created or adopted by this attempt, so a new run ID is permitted.
            self.pending_directory = None;
            Ok(())
        }

        fn acknowledge_directory_result(
            &mut self,
            gate: &TransitionGate,
            path: &Path,
            created: bool,
        ) -> io::Result<()> {
            self.verify_open_receipt(gate)?;
            self.verify_directories()?;
            let attempt = self
                .pending_directory
                .as_ref()
                .filter(|pending| pending.before.named.path == path)
                .ok_or_else(|| refused("no matching directory operation"))?;
            if !created && attempt.kind != DirectoryKind::Stable {
                return Err(refused("exclusive run directories must be newly created"));
            }
            let before = &attempt.before;
            let file = trusted_directory(path, true)?;
            let identity = Identity::capture(&file)?;
            let observed = ControlSnapshot::capture(path)?;
            if observed.named != observed.resolved
                || observed.named.missing != 0
                || observed.named.identities.first() != Some(&identity)
                || if created {
                    before.named.missing != 1 || !materialized(before, &observed, path, &identity)
                } else {
                    *before != observed
                }
            {
                return Err(refused("unexpected broker directory result"));
            }
            let mut refreshed = Vec::with_capacity(self.expected.len());
            for old in &self.expected {
                let current = ControlSnapshot::capture(&old.named.path)?;
                if current != *old && (!created || !materialized(old, &current, path, &identity)) {
                    return Err(refused("unexpected broker control materialization"));
                }
                refreshed.push(current);
            }
            verify_directory(path, &file, true)?;
            self.expected = refreshed;
            self.directories.push((path.to_owned(), file));
            self.verify_expected()?;
            self.pending_directory = None;
            Ok(())
        }

        pub(crate) fn mark_provisioned(
            &mut self,
            gate: &TransitionGate,
            run: &Path,
            manifest: &Path,
        ) -> io::Result<()> {
            self.verify_provision_open(gate)?;
            let plan = self
                .plan
                .as_ref()
                .ok_or_else(|| refused("missing broker state plan"))?;
            if self.pending_directory.is_some()
                || run.parent() != Some(plan.runs.as_path())
                || manifest.parent() != Some(plan.manifests.as_path())
                || run.file_name() != manifest.file_name()
                || !plan
                    .stable
                    .iter()
                    .map(PathBuf::as_path)
                    .chain([run, manifest])
                    .all(|path| self.directories.iter().any(|(saved, _)| saved == path))
                || self.directories.len() != plan.stable.len() + 2
            {
                return Err(refused("broker state provisioning is incomplete"));
            }
            self.phase = Phase::Provisioned;
            Ok(())
        }

        pub(crate) fn begin_discovery(&mut self, gate: &TransitionGate) -> io::Result<()> {
            if self.phase != Phase::Provisioned {
                return Err(refused("broker discovery is not available"));
            }
            // An eligible discovery is one-shot even if the first check fails.
            self.phase = Phase::DiscoveryAttempted;
            self.verify_gate(gate)?;
            self.verify_receipt(&self.transaction()?, OPEN)?;
            self.verify_expected()?;
            self.phase = Phase::DiscoveryOpen;
            Ok(())
        }

        pub(crate) fn abandon_discovery(&mut self) {
            if matches!(
                self.phase,
                Phase::DiscoveryOpen | Phase::DiscoveryValidating
            ) {
                self.phase = Phase::DiscoveryAttempted;
            }
        }

        pub(crate) fn consume_discovery_validation(
            &mut self,
            gate: &TransitionGate,
        ) -> io::Result<()> {
            if self.phase != Phase::DiscoveryOpen {
                return Err(refused("broker discovery is not open"));
            }
            self.phase = Phase::DiscoveryValidating;
            self.verify_discovery_owner(gate)
        }

        fn verify_discovery_receipt(&self, gate: &TransitionGate) -> io::Result<()> {
            if self.phase != Phase::DiscoveryValidating {
                return Err(refused("broker discovery is not validating"));
            }
            self.verify_gate(gate)?;
            self.verify_receipt(&self.transaction()?, OPEN)?;
            Ok(())
        }

        fn verify_discovery_owner(&self, gate: &TransitionGate) -> io::Result<()> {
            self.verify_discovery_receipt(gate)?;
            self.verify_expected()
        }

        pub(crate) fn bind_discovery_controls(
            &mut self,
            gate: &TransitionGate,
            required: &[PathBuf],
        ) -> io::Result<()> {
            self.verify_discovery_owner(gate)?;
            if self.discovery_controls.is_some()
                || required.is_empty()
                || required.len() > MAX_CONTROLS
                || required.windows(2).any(|pair| pair[0] >= pair[1])
                || !required.iter().all(|path| {
                    self.record
                        .controls()
                        .any(|control| control.named.path == *path)
                })
            {
                return Err(refused(
                    "broker discovery selection is not covered by the reservation",
                ));
            }
            self.discovery_controls = Some(required.to_vec());
            Ok(())
        }

        pub(crate) fn verify_discovery(
            &self,
            gate: &TransitionGate,
            required: &[PathBuf],
        ) -> io::Result<()> {
            self.verify_discovery_owner(gate)?;
            if self.discovery_controls.as_deref() != Some(required) {
                return Err(refused("broker discovery selection changed"));
            }
            Ok(())
        }

        pub(crate) fn authorize_generated_config(
            &mut self,
            gate: &TransitionGate,
            required: &[PathBuf],
            directory: &Path,
            bytes: &[u8],
        ) -> io::Result<()> {
            self.verify_discovery(gate, required)?;
            if self.pending_config.is_some()
                || self.generated_config.is_some()
                || bytes.is_empty()
                || bytes.len() > 65536
                || self.plan.as_ref().and_then(|plan| plan.config.as_deref()) != Some(directory)
            {
                return Err(refused(
                    "generated broker config operation is not available",
                ));
            }
            let path = directory.join("config.json");
            if !required.contains(&directory.to_owned()) || !required.contains(&path) {
                return Err(refused(
                    "generated broker config is not covered by discovery",
                ));
            }
            self.pinned_directory(directory)?;
            let before = ControlSnapshot::capture(&path)?;
            if before.named != before.resolved
                || before.named.missing > 1
                || !self.expected.contains(&before)
            {
                return Err(refused("generated broker config target changed"));
            }
            self.pending_config = Some(GeneratedConfigAttempt {
                before,
                bytes: bytes.to_vec(),
            });
            Ok(())
        }

        pub(crate) fn acknowledge_generated_config(
            &mut self,
            gate: &TransitionGate,
            required: &[PathBuf],
            directory: &Path,
            created: Option<File>,
        ) -> io::Result<()> {
            self.verify_discovery_receipt(gate)?;
            self.verify_directories()?;
            if self.discovery_controls.as_deref() != Some(required)
                || self.generated_config.is_some()
            {
                return Err(refused("unexpected generated config result"));
            }
            let path = directory.join("config.json");
            let attempt = self
                .pending_config
                .as_ref()
                .filter(|attempt| attempt.before.named.path == path)
                .ok_or_else(|| refused("no matching generated config operation"))?;
            let parent = self.pinned_directory(directory)?;
            let file = open_at(
                parent,
                "config.json",
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0,
            )?;
            let identity = Identity::capture(&file)?;
            let current = ControlSnapshot::capture(&path)?;
            if current.named != current.resolved
                || current.named.missing != 0
                || current.named.identities.first() != Some(&identity)
            {
                return Err(refused("generated config identity changed"));
            }
            match &created {
                Some(created)
                    if attempt.before.named.missing == 1
                        && Identity::capture(created)? == identity
                        && materialized(&attempt.before, &current, &path, &identity) => {}
                None if attempt.before.named.missing == 0 && attempt.before == current => {}
                _ => {
                    return Err(refused(
                        "generated config result disagrees with issued operation",
                    ));
                }
            }
            let mut refreshed = Vec::with_capacity(self.expected.len());
            for old in &self.expected {
                let observed = ControlSnapshot::capture(&old.named.path)?;
                if observed != *old
                    && (created.is_none() || !materialized(old, &observed, &path, &identity))
                {
                    return Err(refused("unexpected generated config materialization"));
                }
                refreshed.push(observed);
            }
            let generated = GeneratedConfigFile {
                path,
                file,
                bytes: attempt.bytes.clone(),
            };
            self.verify_generated_config(&generated)?;
            generated.file.sync_all()?;
            parent.sync_all()?;
            self.verify_generated_config(&generated)?;
            self.expected = refreshed;
            self.generated_config = Some(generated);
            self.verify_expected()?;
            self.pending_config = None;
            Ok(())
        }

        pub(crate) fn mark_discovered(
            &mut self,
            gate: &TransitionGate,
            required: &[PathBuf],
        ) -> io::Result<()> {
            self.verify_discovery(gate, required)?;
            if self.pending_config.is_some() {
                return Err(refused("generated config operation is unsettled"));
            }
            self.phase = Phase::Discovered;
            Ok(())
        }

        fn materialized_snapshots(&self) -> io::Result<Vec<ControlSnapshot>> {
            self.verify_expected()?;
            let mut controls = self.expected.clone();
            for (path, file) in &self.directories {
                let current = ControlSnapshot::capture(path)?;
                if current.named != current.resolved
                    || current.named.missing != 0
                    || current.named.identities.first() != Some(&Identity::capture(file)?)
                {
                    return Err(refused("materialized broker directory changed"));
                }
                match controls.iter().find(|saved| saved.named.path == *path) {
                    Some(saved) if *saved != current => {
                        return Err(refused("broker control projection changed"));
                    }
                    Some(_) => {}
                    None => controls.push(current),
                }
            }
            controls.sort_by(|a, b| a.named.path.cmp(&b.named.path));
            Ok(controls)
        }

        pub(crate) fn publish_materialized(&mut self, gate: &TransitionGate) -> io::Result<String> {
            if self.phase != Phase::Discovered || self.materialized.is_some() {
                return Err(refused("materialized broker reservation is not available"));
            }
            self.phase = Phase::ProjectionAttempted;
            self.verify_gate(gate)?;
            let txn = AdmissionTxn::open_active(gate)?;
            if txn.store.path != self.store_path
                || Identity::capture(&txn.store.dir)? != self.store_identity
            {
                return Err(refused("broker control account changed"));
            }
            self.verify_receipt(&txn, OPEN)?;
            let controls = self.materialized_snapshots()?;
            // Preserve the original locked intent. The new claim describes the
            // identities actually materialized by this retained owner.
            let companion = txn.reserve_broker_record(|claim| {
                Ok(BrokerControlRecord {
                    version: 4,
                    kind: Kind::BrokerControls,
                    claim,
                    controls,
                })
            })?;
            let claim = companion.claim().to_owned();
            self.materialized = Some(Box::new(companion));
            self.phase = Phase::Materialized;
            self.verify_materialized(gate)?;
            Ok(claim)
        }

        pub(crate) fn verify_materialized(&self, gate: &TransitionGate) -> io::Result<()> {
            if self.phase != Phase::Materialized {
                return Err(refused(
                    "materialized broker reservation is not acknowledged",
                ));
            }
            self.verify_gate(gate)?;
            let txn = self.transaction()?;
            self.verify_materialized_pair(&txn)
        }

        fn verify_materialized_pair(&self, txn: &AdmissionTxn) -> io::Result<()> {
            self.verify_pair_with_receipt(txn, OPEN).map(|_| ())
        }

        fn verify_pair_with_receipt(
            &self,
            txn: &AdmissionTxn,
            original_receipt: &[u8],
        ) -> io::Result<Store> {
            let receipts = self.verify_receipt(txn, original_receipt)?;
            let companion = self
                .materialized
                .as_ref()
                .ok_or_else(|| refused("missing broker materialized reservation"))?;
            if companion.phase != Phase::Prepared
                || companion.store_path != self.store_path
                || companion.store_identity != self.store_identity
                || companion.record.controls != self.materialized_snapshots()?
            {
                return Err(refused(
                    "broker materialized reservation disagrees with the original owner",
                ));
            }
            companion.verify_receipt(txn, PREPARED)?;
            companion.verify_expected()?;
            Ok(receipts)
        }

        // The companion is only the immutable projection. The original
        // receipt is the sole client-use barrier for the exact linked pair.
        // No recovery path interprets this as fresh dispatch authority.
        pub(crate) fn begin_fixed_fixture_barrier(
            &mut self,
            gate: &TransitionGate,
            mut validate_selection: impl FnMut() -> io::Result<()>,
        ) -> io::Result<()> {
            if self.phase != Phase::Materialized || self.client_barrier.is_some() {
                return Err(refused("broker client barrier is not available"));
            }
            self.phase = Phase::ClientAttempted;
            let plan = self
                .plan
                .as_ref()
                .ok_or_else(|| refused("missing broker state plan"))?;
            let run = self
                .directories
                .get(plan.stable.len())
                .filter(|(path, _)| path.parent() == Some(plan.runs.as_path()))
                .and_then(|(path, _)| path.file_name())
                .and_then(|name| name.to_str())
                .ok_or_else(|| refused("missing broker run identity"))?;
            let companion = self
                .materialized
                .as_ref()
                .ok_or_else(|| refused("missing broker materialized reservation"))?;
            let receipt = format!("broker-controls-client-open-v1\nscope=fixed-fixture-v1\noriginal={}\ncompanion={}\nrun={}\n",self.claim(),companion.claim(),run).into_bytes();
            self.client_barrier = Some(ClientBarrier {
                receipt: receipt.clone(),
                publication: ClientPublication::NotAttempted,
                closing_prior: None,
            });
            validate_selection()?;
            self.verify_gate(gate)?;
            let txn = self.transaction()?;
            let receipts = self.verify_pair_with_receipt(&txn, OPEN)?;
            let barrier = self
                .client_barrier
                .as_mut()
                .expect("recorded client barrier");
            barrier.publication = ClientPublication::Attempted;
            receipts.replace_state(&self.record.claim, &receipt)?;
            barrier.publication = ClientPublication::Published;
            self.verify_pair_with_receipt(&txn, &receipt)?;
            validate_selection()?;
            self.phase = Phase::ClientArmed;
            Ok(())
        }

        pub(crate) fn prepare_fixed_runtime_entry(
            &mut self,
            gate: &TransitionGate,
            mut validate: impl FnMut() -> io::Result<()>,
        ) -> io::Result<()> {
            if self.phase != Phase::ClientArmed {
                return Err(refused("broker runtime entry is not available"));
            }
            self.phase = Phase::RuntimeEntryAttempted;
            let barrier = self
                .client_barrier
                .as_ref()
                .filter(|barrier| barrier.publication == ClientPublication::Published)
                .ok_or_else(|| refused("broker client barrier is not acknowledged"))?;
            validate()?;
            self.verify_gate(gate)?;
            let txn = self.transaction()?;
            self.verify_pair_with_receipt(&txn, &barrier.receipt)?;
            validate()?;
            self.phase = Phase::RuntimeEntryPrepared;
            Ok(())
        }

        pub(crate) fn client_no_dispatch_closing(&self) -> bool {
            self.phase == Phase::ClientNoDispatchClosing
        }

        // Only the sealed no-client adapter can call this closure path. A
        // partially published barrier may be observed/synced, never replayed.
        pub(crate) fn finish_fixture_without_dispatch(
            &mut self,
            gate: &TransitionGate,
        ) -> Result<SettlementOutcome, SettlementError> {
            self.verify_gate(gate)?;
            if matches!(
                self.phase,
                Phase::ClientAttempted
                    | Phase::ClientArmed
                    | Phase::RuntimeEntryAttempted
                    | Phase::RuntimeEntryPrepared
            ) {
                let barrier = self
                    .client_barrier
                    .as_ref()
                    .ok_or_else(|| refused("missing broker client barrier attempt"))?;
                let txn = self.transaction()?;
                let uses = uses(&txn.store, false)?
                    .ok_or_else(|| refused("broker control intent directory missing"))?;
                let receipts = private_child(&uses, "receipts", false)?
                    .ok_or_else(|| refused("broker control receipts missing"))?;
                self.verify_marker(&uses)?;
                let prior =
                    read_record_bounded(&receipts.dir, self.claim(), true, barrier.receipt.len())?;
                let accepted = match barrier.publication {
                    ClientPublication::NotAttempted => prior == OPEN,
                    ClientPublication::Attempted => prior == OPEN || prior == barrier.receipt,
                    ClientPublication::Published => prior == barrier.receipt,
                };
                if !accepted {
                    return Err(refused("broker client barrier receipt changed").into());
                }
                self.verify_pair_with_receipt(&txn, &prior)?;
                sync_receipt(&receipts, self.claim())?;
                self.client_barrier
                    .as_mut()
                    .expect("recorded client barrier")
                    .closing_prior = Some(prior);
                self.phase = Phase::ClientNoDispatchClosing;
            } else if self.phase != Phase::ClientNoDispatchClosing {
                return Err(refused("broker client no-dispatch closure is not confirmed").into());
            }
            let prior = self
                .client_barrier
                .as_ref()
                .and_then(|barrier| barrier.closing_prior.clone())
                .ok_or_else(|| refused("missing acknowledged client closure receipt"))?;
            self.finish_pair(&prior)
        }

        pub(crate) fn materialized_closing(&self) -> bool {
            self.phase == Phase::MaterializedClosing
        }

        pub(crate) fn finish_preparation_only(
            &mut self,
            gate: &TransitionGate,
        ) -> Result<SettlementOutcome, SettlementError> {
            self.verify_gate(gate)?;
            if self.phase == Phase::Materialized {
                self.verify_materialized(gate)?;
                self.phase = Phase::MaterializedClosing;
            } else if self.phase != Phase::MaterializedClosing {
                return Err(
                    refused("broker materialized preparation closure is not confirmed").into(),
                );
            }
            self.finish_pair(OPEN)
        }

        fn finish_pair(&mut self, prior: &[u8]) -> Result<SettlementOutcome, SettlementError> {
            let companion = self
                .materialized
                .as_ref()
                .ok_or_else(|| refused("missing broker materialized reservation"))?;
            if companion.settled.is_none() {
                self.verify_receipt(&self.transaction()?, prior)?;
                self.verify_expected()?;
            }
            let companion_outcome = self
                .materialized
                .as_mut()
                .ok_or_else(|| refused("missing broker materialized reservation"))?
                .finish_without_use()?;
            if !self.marker_unlinked && self.settled.is_none() {
                self.verify_expected()?;
            }
            let result = self.finish_terminal(prior, CLOSED);
            let original_outcome = self.classify_settlement(result)?;
            Ok(if companion_outcome == SettlementOutcome::Settled {
                original_outcome
            } else {
                SettlementOutcome::ReceiptCleanupPending
            })
        }

        pub(crate) fn discovery_closing(&self) -> bool {
            self.phase == Phase::DiscoveryClosing
        }

        pub(crate) fn finish_discovery_only(
            &mut self,
        ) -> Result<SettlementOutcome, SettlementError> {
            if self.phase == Phase::Discovered {
                self.verify_receipt(&self.transaction()?, OPEN)?;
                self.verify_expected()?;
                self.phase = Phase::DiscoveryClosing;
            } else if self.phase != Phase::DiscoveryClosing {
                return Err(refused("broker discovery closure is not confirmed").into());
            }
            if !self.marker_unlinked && self.settled.is_none() {
                self.verify_expected()?;
            }
            let result = self.finish_terminal(OPEN, CLOSED);
            self.classify_settlement(result)
        }

        pub(crate) fn finish_provision_only(
            &mut self,
        ) -> Result<SettlementOutcome, SettlementError> {
            if self.phase == Phase::Provisioned {
                self.verify_receipt(&self.transaction()?, OPEN)?;
                self.verify_expected()?;
                self.phase = Phase::ProvisionClosing;
            } else if self.phase != Phase::ProvisionClosing {
                return Err(refused("broker state provisioning closure is not confirmed").into());
            }
            if !self.marker_unlinked && self.settled.is_none() {
                self.verify_expected()?;
            }
            let result = self.finish_terminal(OPEN, CLOSED);
            self.classify_settlement(result)
        }

        pub(crate) fn claim(&self) -> &str {
            &self.record.claim
        }

        fn transaction(&self) -> io::Result<AdmissionTxn> {
            let txn = AdmissionTxn::open_existing(&self.store_path)?;
            if Identity::from_metadata(&txn.store.dir.metadata()?)? != self.store_identity {
                return Err(refused("broker control registry identity changed"));
            }
            Ok(txn)
        }

        fn verify_marker(&self, uses: &Store) -> io::Result<()> {
            let claim = self.claim();
            if self.marker_unlinked {
                return match stat_at(&uses.dir, claim) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                    Ok(_) => Err(refused("removed broker control marker reappeared")),
                };
            }
            let bytes = read_record_bounded(&uses.dir, claim, true, MAX_USE_BYTES)?;
            if BrokerControlRecord::decode(&bytes, claim)? != self.record
                || !same_file(&self.lease.0, &OwnerLease::open(uses, claim)?)?
            {
                return Err(refused("broker control owner identity changed"));
            }
            Ok(())
        }

        pub(crate) fn finish_without_use(&mut self) -> Result<SettlementOutcome, SettlementError> {
            if !matches!(self.phase, Phase::Prepared | Phase::NoUseClosing) {
                return Err(refused("broker control use may have begun").into());
            }
            self.phase = Phase::NoUseClosing;
            let result = self.finish_terminal(PREPARED, NOT_USED);
            self.classify_settlement(result)
        }
        fn classify_settlement(
            &self,
            result: io::Result<SettlementOutcome>,
        ) -> Result<SettlementOutcome, SettlementError> {
            match result {
                Err(error) if self.marker_unlinked => {
                    Err(SettlementError::DeletionUncertain(error))
                }
                Err(error) => Err(SettlementError::NotConfirmed(error)),
                Ok(outcome) => Ok(outcome),
            }
        }

        fn finish_terminal(
            &mut self,
            prior: &[u8],
            terminal: &[u8],
        ) -> io::Result<SettlementOutcome> {
            if let Some(outcome) = self.settled {
                return Ok(outcome);
            }
            let txn = self.transaction()?;
            let uses = uses(&txn.store, false)?
                .ok_or_else(|| refused("broker control intent directory missing"))?;
            let receipts = private_child(&uses, "receipts", false)?
                .ok_or_else(|| refused("broker control receipts missing"))?;
            self.verify_marker(&uses)?;
            let claim = self.record.claim.clone();
            match read_record_bounded(&receipts.dir, &claim, true, prior.len().max(64))? {
                state if state == prior && !self.marker_unlinked && !self.terminal_published => {
                    self.terminal_attempted = true;
                    receipts.replace_state(&claim, terminal)?;
                }
                state if state == terminal && self.terminal_attempted => {
                    sync_receipt(&receipts, &claim)?
                }
                _ => {
                    return Err(refused(
                        "broker control closure evidence disagrees with receipt",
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
}
