//! Offline host-private path provisioning. No Docker or project configuration access.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// Paths reserved for one run; dropping this value never removes evidence.
#[derive(Debug)]
pub struct HostRunState {
    pub config: PathBuf,
    pub stage_root: PathBuf,
    pub run_directory: PathBuf,
    pub manifest_directory: PathBuf,
    pub lease_root: PathBuf,
    /// Stable private root for offline stack volume registries.
    pub stacks_root: PathBuf,
    pub run_id: String,
}

/// Static diagnostics that never contain host paths or user input.
#[derive(Debug, thiserror::Error)]
#[error("host private state unavailable")]
pub struct StaticRedactedError;

use crate::worktree_trust::transition::TransitionGate;

#[cfg(test)]
use crate::worktree_trust::admission::BrokerControlOwner;

/// Pure path layout, shared by the provisioner and the early control planner.
pub(crate) struct HostStateLayout {
    root: PathBuf,
    pub(crate) config: PathBuf,
    stage_root: PathBuf,
    manifests: PathBuf,
    runs: PathBuf,
    stacks_root: PathBuf,
    lease_root: PathBuf,
}

impl HostStateLayout {
    pub(crate) fn for_home(home: &Path) -> Self {
        let root = home.join(".pithos-broker");
        Self {
            config: root.join("config"),
            stage_root: root.join("stage"),
            manifests: root.join("manifest"),
            runs: root.join("runs"),
            stacks_root: root.join("stacks"),
            lease_root: home.join(".pithos-home-leases"),
            root,
        }
    }

    #[cfg(test)]
    pub(crate) fn controls(&self) -> Vec<PathBuf> {
        vec![
            self.root.clone(),
            self.config.clone(),
            self.config.join("config.json"),
            self.stage_root.clone(),
            self.manifests.clone(),
            self.runs.clone(),
            self.stacks_root.clone(),
            self.lease_root.clone(),
        ]
    }
}

enum ProvisionFence<'a> {
    Inactive(&'a TransitionGate),
    #[cfg(test)]
    Active(&'a TransitionGate, &'a mut BrokerControlOwner),
}

impl ProvisionFence<'_> {
    fn verify(&self) -> Result<(), StaticRedactedError> {
        match self {
            Self::Inactive(gate) => gate.verify_inactive().map_err(|_| StaticRedactedError),
            #[cfg(test)]
            Self::Active(_, _) => Ok(()),
        }
    }

    fn begin(
        &mut self,
        _stable: &[PathBuf],
        _runs: &Path,
        _manifests: &Path,
        _config: &Path,
    ) -> Result<(), StaticRedactedError> {
        match self {
            Self::Inactive(gate) => gate.verify_inactive().map_err(|_| StaticRedactedError),
            #[cfg(test)]
            Self::Active(gate, owner) => owner
                .begin_provision(gate, _stable, _runs, _manifests, Some(_config))
                .map_err(|_| StaticRedactedError),
        }
    }

    fn directory(&mut self, _path: &Path, _step: DirectoryStep) -> Result<(), StaticRedactedError> {
        match self {
            Self::Inactive(_) => Ok(()),
            #[cfg(test)]
            Self::Active(gate, owner) => match _step {
                DirectoryStep::Before => owner.authorize_directory(gate, _path),
                DirectoryStep::Created => owner.acknowledge_directory(gate, _path),
                DirectoryStep::Existing => owner.acknowledge_existing_directory(gate, _path),
                DirectoryStep::Collision => owner.acknowledge_collision(gate, _path),
            }
            .map_err(|_| StaticRedactedError),
        }
    }

    fn finish(&mut self, _run: &Path, _manifest: &Path) -> Result<(), StaticRedactedError> {
        match self {
            Self::Inactive(_) => Ok(()),
            #[cfg(test)]
            Self::Active(gate, owner) => owner
                .mark_provisioned(gate, _run, _manifest)
                .map_err(|_| StaticRedactedError),
        }
    }
}

#[derive(Clone, Copy)]
enum DirectoryStep {
    Before,
    Created,
    Existing,
    Collision,
}

impl HostRunState {
    #[cfg(test)]
    pub(crate) fn provision_active(
        home: &Path,
        workspace: &Path,
        gate: &TransitionGate,
        owner: &mut BrokerControlOwner,
    ) -> Result<Self, StaticRedactedError> {
        Self::provision_inner(
            home,
            workspace,
            ProvisionFence::Active(gate, owner),
            fill_run_id,
        )
    }

    /// Create or validate private host state without consulting Docker.
    /// Existing entries are never chmod'ed or removed, including after failure.
    pub fn provision(home: &Path, workspace: &Path) -> Result<Self, StaticRedactedError> {
        let gate = crate::worktree_trust::transition::TransitionGate::enter_inactive_launch()
            .map_err(|_| StaticRedactedError)?;
        Self::provision_under(home, workspace, &gate)
    }

    pub(crate) fn provision_under(
        home: &Path,
        workspace: &Path,
        gate: &TransitionGate,
    ) -> Result<Self, StaticRedactedError> {
        Self::provision_inner(home, workspace, ProvisionFence::Inactive(gate), fill_run_id)
    }

    fn provision_inner(
        home: &Path,
        workspace: &Path,
        mut fence: ProvisionFence<'_>,
        fill: impl FnMut(&mut [u8; 16]) -> Result<(), StaticRedactedError>,
    ) -> Result<Self, StaticRedactedError> {
        fence.verify()?;
        let uid = effective_uid()?;
        if !trusted(home, uid, false) || !trusted(workspace, uid, false) {
            return Err(StaticRedactedError);
        }
        let HostStateLayout {
            root,
            config,
            stage_root,
            manifests,
            runs,
            stacks_root,
            lease_root,
        } = HostStateLayout::for_home(home);
        if [
            &root,
            &config,
            &stage_root,
            &manifests,
            &runs,
            &stacks_root,
            &lease_root,
        ]
        .iter()
        .any(|path| path.starts_with(workspace) || workspace.starts_with(path))
        {
            return Err(StaticRedactedError);
        }

        // Preflight the entire existing tree before creating even the empty
        // Docker config.
        for path in [
            &root,
            &config,
            &stage_root,
            &manifests,
            &runs,
            &stacks_root,
            &lease_root,
        ] {
            if exists(path)? && !trusted(path, uid, true) {
                return Err(StaticRedactedError);
            }
        }
        // Empty, or only the private generated `config.json` (Docker Desktop's
        // buildx plugin entry). Discovery validates its exact content.
        if exists(&config)? {
            for entry in fs::read_dir(&config).map_err(|_| StaticRedactedError)? {
                let entry = entry.map_err(|_| StaticRedactedError)?;
                let meta = fs::symlink_metadata(entry.path()).map_err(|_| StaticRedactedError)?;
                if entry.file_name() != "config.json"
                    || !meta.is_file()
                    || meta.mode() & 0o777 != 0o600
                    || meta.uid() != uid
                    || meta.nlink() != 1
                {
                    return Err(StaticRedactedError);
                }
            }
        }

        let stable = [
            &root,
            &config,
            &stage_root,
            &manifests,
            &runs,
            &stacks_root,
            &lease_root,
        ];
        fence.begin(&stable.map(|path| path.clone()), &runs, &manifests, &config)?;
        for path in stable {
            fence.directory(path, DirectoryStep::Before)?;
            let step = create_private(path, uid)?;
            fence.directory(path, step)?;
        }
        // Make the stable parents durable before selecting a run name, so a
        // later manifest failure cannot erase the newly named run's parent.
        sync_dir(&root)?;
        sync_dir(home)?;
        let (run_id, run_directory, manifest_directory) =
            exclusive_run_checked(&runs, &manifests, fill, |path, step| {
                fence.directory(path, step)
            })?;
        if !trusted(&run_directory, uid, true) || !trusted(&manifest_directory, uid, true) {
            return Err(StaticRedactedError);
        }
        // Sync new directories and containing directories before publishing paths.
        for path in [
            &run_directory,
            &manifest_directory,
            &runs,
            &manifests,
            &config,
            &stage_root,
            &stacks_root,
            &root,
            &lease_root,
            home,
        ] {
            sync_dir(path)?;
        }
        fence.finish(&run_directory, &manifest_directory)?;
        Ok(Self {
            config,
            stage_root,
            run_directory,
            manifest_directory,
            lease_root,
            stacks_root,
            run_id,
        })
    }
}

fn fill_run_id(bytes: &mut [u8; 16]) -> Result<(), StaticRedactedError> {
    getrandom::fill(bytes).map_err(|_| StaticRedactedError)
}

// A test-controlled entropy source exercises the otherwise astronomically
// unlikely collision path. Production always supplies OS randomness.
#[cfg(test)]
fn exclusive_run(
    runs: &Path,
    manifests: &Path,
    fill: impl FnMut(&mut [u8; 16]) -> Result<(), StaticRedactedError>,
) -> Result<(String, PathBuf, PathBuf), StaticRedactedError> {
    exclusive_run_checked(runs, manifests, fill, |_, _| Ok(()))
}

fn exclusive_run_checked(
    runs: &Path,
    manifests: &Path,
    mut fill: impl FnMut(&mut [u8; 16]) -> Result<(), StaticRedactedError>,
    mut directory: impl FnMut(&Path, DirectoryStep) -> Result<(), StaticRedactedError>,
) -> Result<(String, PathBuf, PathBuf), StaticRedactedError> {
    for _ in 0..16 {
        let mut bytes = [0u8; 16];
        fill(&mut bytes)?;
        let run_id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let run_directory = runs.join(&run_id);
        directory(&run_directory, DirectoryStep::Before)?;
        match private_builder().create(&run_directory) {
            Ok(()) => {
                directory(&run_directory, DirectoryStep::Created)?;
                // Persist the run name before touching its manifest. On failure,
                // retain this run as evidence rather than choosing another ID.
                sync_dir(&run_directory)?;
                sync_dir(runs)?;
                let manifest_directory = manifests.join(&run_id);
                directory(&manifest_directory, DirectoryStep::Before)?;
                private_builder()
                    .create(&manifest_directory)
                    .map_err(|_| StaticRedactedError)?;
                directory(&manifest_directory, DirectoryStep::Created)?;
                sync_dir(&manifest_directory)?;
                sync_dir(manifests)?;
                return Ok((run_id, run_directory, manifest_directory));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                directory(&run_directory, DirectoryStep::Collision)?;
                continue;
            }
            Err(_) => return Err(StaticRedactedError),
        }
    }
    Err(StaticRedactedError)
}

fn effective_uid() -> Result<u32, StaticRedactedError> {
    // SAFETY: geteuid is a scalar process query with no pointers or failure sentinel.
    let uid = unsafe { libc::geteuid() };
    (uid != 0).then_some(uid).ok_or(StaticRedactedError)
}

fn trusted(path: &Path, uid: u32, private: bool) -> bool {
    if !path.is_absolute()
        || !fs::canonicalize(path).is_ok_and(|canonical| canonical.as_os_str() == path.as_os_str())
    {
        return false;
    }
    path.ancestors().all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|meta| {
            let sticky_root = ancestor != path && meta.uid() == 0 && meta.mode() & 0o1000 != 0;
            meta.is_dir()
                && [0, uid].contains(&meta.uid())
                && (meta.mode() & 0o022 == 0 || sticky_root)
                && (ancestor != path
                    || meta.uid() == uid && (!private || meta.mode() & 0o7777 == 0o700))
        })
    })
}

fn exists(path: &Path) -> Result<bool, StaticRedactedError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(StaticRedactedError),
    }
}

fn private_builder() -> DirBuilder {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    builder
}

fn create_private(path: &Path, uid: u32) -> Result<DirectoryStep, StaticRedactedError> {
    let step = match private_builder().create(path) {
        Ok(()) => DirectoryStep::Created,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => DirectoryStep::Existing,
        Err(_) => return Err(StaticRedactedError),
    };
    trusted(path, uid, true)
        .then_some(step)
        .ok_or(StaticRedactedError)
}

fn sync_dir(path: &Path) -> Result<(), StaticRedactedError> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| StaticRedactedError)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_broker_state_provision_retains_planned_controls_until_explicit_close() {
        use crate::worktree_trust::{
            admission::{AdmissionTxn, EngineOrigin, SettlementOutcome},
            mounts::HostBind,
            transition::TransitionGate,
        };
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let account = root.join("account");
        let home = root.join("home");
        let workspace = root.join("project");
        for path in [&account, &home, &workspace] {
            private_builder().create(path).unwrap();
        }
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let broker = home.join(".pithos-broker");
        let controls = [
            broker.clone(),
            broker.join("config"),
            broker.join("config/config.json"),
            broker.join("stage"),
            broker.join("runs"),
            broker.join("manifest"),
            broker.join("stacks"),
            home.join(".pithos-home-leases"),
        ];
        let open = || AdmissionTxn::open_active(&gate).unwrap();
        let mut owner = open().reserve_broker_controls(&controls).unwrap();
        let claim = owner.claim().to_owned();
        let receipt = account
            .join(".pithos-worktree-admission-v1/registry/uses/receipts")
            .join(&claim);
        let marker = receipt.parent().unwrap().parent().unwrap().join(&claim);
        let record = fs::read(&marker).unwrap();
        let origin = EngineOrigin::new([5; 32], "fixture-daemon".into()).unwrap();
        let writer = || open().reserve_helper(&[HostBind::same_path(&home)], origin.clone());
        assert!(writer().is_err());
        assert!(!broker.exists());
        let state = HostRunState::provision_active(&home, &workspace, &gate, &mut owner)
            .expect("actual protected state provisioning");
        assert_eq!(fs::read(&receipt).unwrap(), b"broker-controls-open-v1\n");
        assert_eq!(
            fs::read(&marker).unwrap(),
            record,
            "original missing-path evidence is immutable"
        );
        assert!(state.run_directory.is_dir() && state.manifest_directory.is_dir());
        assert!(writer().is_err());
        assert!(owner.finish_without_use().is_err());
        assert!(HostRunState::provision_active(&home, &workspace, &gate, &mut owner).is_err());
        assert_eq!(
            owner.finish_provision_only().unwrap(),
            SettlementOutcome::Settled
        );
        assert!(state.run_directory.is_dir() && state.manifest_directory.is_dir());
        assert!(!marker.exists() && !receipt.exists());
        assert!(writer().is_ok());
    }

    #[test]
    fn active_broker_state_provision_preserves_debt_across_publication_faults() {
        use crate::worktree_trust::{
            admission::{AdmissionTxn, EngineOrigin, SettlementOutcome},
            fail_next_publication_sync,
            mounts::HostBind,
        };
        for mode in [
            "wrong-account",
            "incomplete-controls",
            "open-sync",
            "close-sync",
            "existing-state",
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().canonicalize().unwrap();
            let account = root.join("account");
            let other = root.join("other-account");
            let home = root.join("home");
            let workspace = root.join("project");
            for path in [&account, &other, &home, &workspace] {
                private_builder().create(path).unwrap();
            }
            let gate = TransitionGate::active_fixture(&account).unwrap();
            let other_gate = TransitionGate::active_fixture(&other).unwrap();
            let broker = home.join(".pithos-broker");
            let mut controls = vec![
                broker.clone(),
                broker.join("config"),
                broker.join("config/config.json"),
                broker.join("stage"),
                broker.join("runs"),
                broker.join("manifest"),
                broker.join("stacks"),
                home.join(".pithos-home-leases"),
            ];
            if mode == "incomplete-controls" {
                controls.pop();
            }
            let open = || AdmissionTxn::open_active(&gate).unwrap();
            let mut owner = open().reserve_broker_controls(&controls).unwrap();
            let origin = EngineOrigin::new([6; 32], "fixture-daemon".into()).unwrap();
            let writer = || open().reserve_helper(&[HostBind::same_path(&home)], origin.clone());
            let receipt = account
                .join(".pithos-worktree-admission-v1/registry/uses/receipts")
                .join(owner.claim());
            let marker = receipt
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(owner.claim());
            let saved = fs::read(&marker).unwrap();
            if mode == "open-sync" {
                fail_next_publication_sync();
            }
            let selected_gate = if mode == "wrong-account" {
                &other_gate
            } else {
                &gate
            };
            let result =
                HostRunState::provision_active(&home, &workspace, selected_gate, &mut owner);
            match mode {
                "wrong-account" | "incomplete-controls" | "open-sync" => {
                    assert!(result.is_err(), "{mode}");
                    assert!(!broker.exists(), "{mode}");
                    assert_eq!(fs::read(&marker).unwrap(), saved);
                    assert!(writer().is_err());
                    if mode == "open-sync" {
                        assert_eq!(fs::read(&receipt).unwrap(), b"broker-controls-open-v1\n");
                        assert!(owner.finish_without_use().is_err());
                        assert!(owner.finish_provision_only().is_err());
                        assert!(
                            HostRunState::provision_active(&home, &workspace, &gate, &mut owner)
                                .is_err()
                        );
                        drop(owner);
                        assert!(writer().is_err());
                    } else {
                        assert_eq!(
                            fs::read(&receipt).unwrap(),
                            b"broker-controls-prepared-v1\n"
                        );
                        assert_eq!(
                            owner.finish_without_use().unwrap(),
                            SettlementOutcome::Settled
                        );
                        assert!(writer().is_ok());
                    }
                }
                "close-sync" | "existing-state" => {
                    let first = result.unwrap();
                    if mode == "close-sync" {
                        fail_next_publication_sync();
                        assert!(owner.finish_provision_only().is_err());
                        assert_eq!(fs::read(&receipt).unwrap(), b"broker-controls-closed-v1\n");
                        assert_eq!(fs::read(&marker).unwrap(), saved);
                        assert!(writer().is_err());
                        assert!(owner.finish_without_use().is_err());
                    }
                    assert_eq!(
                        owner.finish_provision_only().unwrap(),
                        SettlementOutcome::Settled
                    );
                    assert!(first.run_directory.is_dir() && first.manifest_directory.is_dir());
                    if mode == "existing-state" {
                        fs::write(first.run_directory.join("evidence"), b"retain").unwrap();
                        let mut second = open().reserve_broker_controls(&controls).unwrap();
                        let next =
                            HostRunState::provision_active(&home, &workspace, &gate, &mut second)
                                .unwrap();
                        assert_ne!(first.run_id, next.run_id);
                        assert_eq!(
                            fs::read(first.run_directory.join("evidence")).unwrap(),
                            b"retain"
                        );
                        assert_eq!(
                            second.finish_provision_only().unwrap(),
                            SettlementOutcome::Settled
                        );
                    }
                    assert!(writer().is_ok());
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn active_broker_state_provision_preserves_exclusive_run_collision_boundaries() {
        use crate::worktree_trust::admission::{AdmissionTxn, SettlementOutcome};
        for mode in ["run-collision", "manifest-collision"] {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().canonicalize().unwrap();
            let account = root.join("account");
            let home = root.join("home");
            let workspace = root.join("project");
            for path in [&account, &home, &workspace] {
                private_builder().create(path).unwrap();
            }
            let gate = TransitionGate::active_fixture(&account).unwrap();
            let broker = home.join(".pithos-broker");
            let runs = broker.join("runs");
            let manifests = broker.join("manifest");
            let stable = [
                broker.clone(),
                broker.join("config"),
                broker.join("stage"),
                manifests.clone(),
                runs.clone(),
                broker.join("stacks"),
                home.join(".pithos-home-leases"),
            ];
            for path in [&broker, &runs, &manifests] {
                private_builder().create(path).unwrap();
            }
            let collision = if mode == "run-collision" {
                &runs
            } else {
                &manifests
            }
            .join("00".repeat(16));
            private_builder().create(&collision).unwrap();
            fs::write(collision.join("evidence"), b"old").unwrap();
            let mut owner = AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_broker_controls(&stable)
                .unwrap();
            let receipt = account
                .join(".pithos-worktree-admission-v1/registry/uses/receipts")
                .join(owner.claim());
            let marker = receipt
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(owner.claim());
            let mut calls = 0;
            let result = HostRunState::provision_inner(
                &home,
                &workspace,
                ProvisionFence::Active(&gate, &mut owner),
                |bytes| {
                    bytes.fill(calls);
                    calls += 1;
                    Ok(())
                },
            );
            assert_eq!(fs::read(collision.join("evidence")).unwrap(), b"old");
            assert_eq!(fs::read(&receipt).unwrap(), b"broker-controls-open-v1\n");
            if mode == "run-collision" {
                let state = result.unwrap();
                assert_eq!(calls, 2);
                assert_eq!(state.run_id, "01".repeat(16));
                assert_eq!(
                    owner.finish_provision_only().unwrap(),
                    SettlementOutcome::Settled
                );
                assert!(!marker.exists());
            } else {
                assert!(result.is_err());
                assert_eq!(calls, 1);
                assert!(runs.join("00".repeat(16)).is_dir());
                assert!(!runs.join("01".repeat(16)).exists());
                assert!(owner.finish_provision_only().is_err());
                assert!(owner.finish_without_use().is_err());
                assert!(
                    HostRunState::provision_active(&home, &workspace, &gate, &mut owner).is_err()
                );
                assert!(marker.exists());
                assert_eq!(fs::read(&receipt).unwrap(), b"broker-controls-open-v1\n");
            }
        }
    }

    #[test]
    fn collision_retries_without_adopting_or_removing_previous_evidence() {
        let root = tempfile::tempdir().unwrap();
        let runs = root.path().join("runs");
        let manifests = root.path().join("manifest");
        private_builder().create(&runs).unwrap();
        private_builder().create(&manifests).unwrap();
        let old = runs.join("00".repeat(16));
        private_builder().create(&old).unwrap();
        fs::write(old.join("evidence"), b"preserve").unwrap();
        let mut attempts = 0;
        let (id, fresh, manifest) = exclusive_run(&runs, &manifests, |bytes| {
            attempts += 1;
            bytes.fill(if attempts == 1 { 0 } else { 1 });
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(id, "01".repeat(16));
        assert_eq!(fresh, runs.join(&id));
        assert_eq!(manifest, manifests.join(&id));
        assert_eq!(fs::read(old.join("evidence")).unwrap(), b"preserve");
        assert_eq!(fs::read_dir(fresh).unwrap().count(), 0);
    }

    #[test]
    fn repeated_collision_fails_without_touching_existing_run() {
        let root = tempfile::tempdir().unwrap();
        let runs = root.path().join("runs");
        let manifests = root.path().join("manifest");
        private_builder().create(&runs).unwrap();
        private_builder().create(&manifests).unwrap();
        let old = runs.join("00".repeat(16));
        private_builder().create(&old).unwrap();
        let mut attempts = 0;
        assert!(
            exclusive_run(&runs, &manifests, |bytes| {
                attempts += 1;
                bytes.fill(0);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(attempts, 16);
        assert!(old.is_dir());
    }

    #[test]
    fn manifest_collision_retains_named_run_and_does_not_retry() {
        let root = tempfile::tempdir().unwrap();
        let runs = root.path().join("runs");
        let manifests = root.path().join("manifest");
        private_builder().create(&runs).unwrap();
        private_builder().create(&manifests).unwrap();
        let id = "00".repeat(16);
        private_builder().create(manifests.join(&id)).unwrap();
        fs::write(manifests.join(&id).join("evidence"), b"keep").unwrap();
        let mut attempts = 0;
        assert!(
            exclusive_run(&runs, &manifests, |bytes| {
                attempts += 1;
                bytes.fill(if attempts == 1 { 0 } else { 1 });
                Ok(())
            })
            .is_err()
        );
        assert_eq!(attempts, 1);
        assert!(runs.join(&id).is_dir());
        assert!(!runs.join("01".repeat(16)).exists());
        assert_eq!(
            fs::read(manifests.join(&id).join("evidence")).unwrap(),
            b"keep"
        );
    }
}
