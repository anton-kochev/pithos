//! Host Docker selection; never an activation or launch authority.
// The plain active-policy owner is still under development. No production
// launcher selects this path until the rest of admission is ready.
#[allow(dead_code)]
pub(super) mod plain;
use super::{ManagedDocker, PreflightError};
use crate::worktree_trust::transition::TransitionGate;
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

fn candidate_exists(path: &Path) -> Result<bool, PreflightError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(PreflightError::InvalidSelection),
    }
}

/// Explicit, already captured host inputs; no process environment is read here.
#[derive(Default)]
pub struct HostDockerSnapshot {
    pub path: Option<OsString>,
    pub docker_host: Option<OsString>,
    pub docker_context: Option<OsString>,
    pub docker_config: Option<OsString>,
    pub home: Option<OsString>,
    pub broker_config: Option<PathBuf>,
}

/// Canonical paths only; downstream owners must revalidate before use.
#[derive(Debug, PartialEq, Eq)]
pub struct DockerSelection {
    pub executable: PathBuf,
    pub socket: PathBuf,
    pub config: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CandidateSelection {
    pub(crate) executable: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) config: PathBuf,
}

#[cfg(test)]
impl CandidateSelection {
    pub(crate) fn control_names(&self) -> Result<Vec<PathBuf>, PreflightError> {
        let mut paths = Vec::new();
        for named in [&self.executable, &self.socket, &self.config] {
            paths.push(named.clone());
            paths.push(planned_control_route(named)?);
        }
        let resolved_config = planned_control_route(&self.config)?;
        let config_file = resolved_config.join("config.json");
        if fs::symlink_metadata(&config_file).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(PreflightError::InvalidSelection);
        }
        paths.extend([self.config.join("config.json"), config_file]);
        if cfg!(target_os = "macos") {
            paths.extend(desktop_control_names(&self.executable)?);
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
fn desktop_control_names(executable: &Path) -> Result<[PathBuf; 4], PreflightError> {
    let executable = planned_control_route(executable)?;
    let plugins = executable
        .parent()
        .and_then(Path::parent)
        .ok_or(PreflightError::InvalidSelection)?
        .join("cli-plugins");
    let resolved = planned_control_route(&plugins)?;
    let resolved_leaf = resolved.join("docker-buildx");
    // The existing Desktop selection accepts a regular buildx file, not
    // another alias. Keep absent names but refuse unsupported file routes.
    match fs::symlink_metadata(&resolved_leaf) {
        Ok(meta) if meta.is_file() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(PreflightError::InvalidSelection),
    }
    Ok([
        plugins.join("docker-buildx"),
        resolved_leaf,
        plugins,
        resolved,
    ])
}

// The generated lane supports canonical paths, absent suffixes and one
// direct absolute alias. Do not silently discard intermediate symlink routes.
#[cfg(test)]
pub(crate) fn planned_control_route(path: &Path) -> Result<PathBuf, PreflightError> {
    let invalid = PreflightError::InvalidSelection;
    if !path.is_absolute() {
        return Err(invalid);
    }
    let mut prefix = path;
    while !candidate_exists(prefix)? {
        prefix = prefix.parent().ok_or(invalid)?;
    }
    let resolved = prefix.canonicalize().map_err(|_| invalid)?;
    if resolved.as_os_str() != prefix.as_os_str() {
        let parent = prefix.parent().ok_or(invalid)?;
        if parent.canonicalize().map_err(|_| invalid)?.as_os_str() != parent.as_os_str()
            || fs::read_link(prefix).map_err(|_| invalid)?.as_os_str() != resolved.as_os_str()
        {
            return Err(invalid);
        }
    }
    let suffix = path.strip_prefix(prefix).map_err(|_| invalid)?;
    if suffix.as_os_str().is_empty() {
        Ok(resolved)
    } else {
        Ok(resolved.join(suffix))
    }
}

impl HostDockerSnapshot {
    /// Validate host selections without executing Docker. The private Desktop
    /// plugin configuration may be created while the inactive gate is held.
    pub fn discover(&self) -> Result<DockerSelection, PreflightError> {
        let gate = TransitionGate::enter_inactive_launch()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        self.discover_under(&gate)
    }

    pub(crate) fn discover_under(
        &self,
        gate: &TransitionGate,
    ) -> Result<DockerSelection, PreflightError> {
        gate.verify_inactive()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let CandidateSelection {
            executable,
            socket,
            config,
        } = self.select_names()?;
        let invalid = PreflightError::InvalidSelection;
        let generated = self.generated_config(&executable)?;
        gate.verify_inactive()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        if let Some(bytes) = &generated {
            if let GeneratedConfigWrite::Created(file) =
                write_generated_config(&config, bytes).map_err(|_| invalid)?
            {
                drop(file);
            }
        }
        let endpoint = format!("unix://{}", socket.to_str().ok_or(invalid)?);
        ManagedDocker::validate_selection(&executable, &endpoint, &config)?;
        self.verify_broker_config(&config, generated.as_deref())?;
        Ok(DockerSelection {
            executable: fs::canonicalize(&executable).map_err(|_| invalid)?,
            socket: fs::canonicalize(&socket).map_err(|_| invalid)?,
            config: fs::canonicalize(&config).map_err(|_| invalid)?,
        })
    }

    fn generated_config(&self, executable: &Path) -> Result<Option<Vec<u8>>, PreflightError> {
        // The broker's own private config may carry exactly one generated entry:
        // the buildx plugin directory beside the selected Docker Desktop CLI.
        Ok(if self.docker_config.is_none() {
            let resolved =
                fs::canonicalize(executable).map_err(|_| PreflightError::InvalidSelection)?;
            super::managed::desktop_plugin_dir(&resolved)
                .and_then(|dir| super::managed::desktop_plugin_config(&dir))
        } else {
            None
        })
    }

    fn verify_broker_config(
        &self,
        config: &Path,
        generated: Option<&[u8]>,
    ) -> Result<(), PreflightError> {
        if self.docker_config.is_none() {
            let invalid = PreflightError::InvalidSelection;
            let mut entries = fs::read_dir(config).map_err(|_| invalid)?;
            if entries.next().is_some()
                && generated != fs::read(config.join("config.json")).ok().as_deref()
            {
                return Err(invalid);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn discover_read_only_under(
        &self,
        gate: &TransitionGate,
        owner: &mut crate::worktree_trust::admission::BrokerControlOwner,
        expected: &CandidateSelection,
    ) -> Result<super::FrozenHostSelection, PreflightError> {
        self.discover_prepared_under(gate, owner, expected, false)
    }

    #[cfg(test)]
    pub(crate) fn discover_prepared_under(
        &self,
        gate: &TransitionGate,
        owner: &mut crate::worktree_trust::admission::BrokerControlOwner,
        expected: &CandidateSelection,
        allow_generated: bool,
    ) -> Result<super::FrozenHostSelection, PreflightError> {
        let unavailable = |_| PreflightError::WorktreeAdmission;
        let result = (|| {
            owner
                .consume_discovery_validation(gate)
                .map_err(unavailable)?;
            let names = self.select_names()?;
            if &names != expected {
                return Err(PreflightError::Changed);
            }
            let required = names.control_names()?;
            owner
                .bind_discovery_controls(gate, &required)
                .map_err(unavailable)?;
            let generated = self.generated_config(&names.executable)?;
            if let Some(bytes) = &generated {
                if !allow_generated {
                    return Err(PreflightError::WorktreeAdmission);
                }
                write_protected_generated_config(gate, owner, &required, &names.config, bytes)?;
            }
            let verify = || owner.verify_discovery(gate, &required).map_err(unavailable);
            verify()?;
            let endpoint = format!(
                "unix://{}",
                names
                    .socket
                    .to_str()
                    .ok_or(PreflightError::InvalidSelection)?
            );
            let mut proof =
                ManagedDocker::freeze_host_selection(&names.executable, &endpoint, &names.config)?;
            // The protected writer already acknowledged the exact generated
            // bytes with a bounded read. The frozen proof checks the directory
            // shape and file again. For a broker default without a generated
            // entry, require an empty directory without reading file contents.
            if self.docker_config.is_none()
                && generated.is_none()
                && fs::read_dir(&names.config)
                    .map_err(|_| PreflightError::InvalidSelection)?
                    .next()
                    .is_some()
            {
                return Err(PreflightError::InvalidSelection);
            }
            proof.verify()?;
            verify()?;
            if self.select_names()? != names || names.control_names()? != required {
                return Err(PreflightError::Changed);
            }
            Ok(proof)
        })();
        if result.is_err() {
            owner.abandon_discovery();
        }
        result
    }

    // Pick the supplied names without validating trust or generating config.
    // A broker config path need not exist yet; this is only a candidate plan.
    pub(crate) fn select_names(&self) -> Result<CandidateSelection, PreflightError> {
        let invalid = PreflightError::InvalidSelection;
        // Even "default" is not resolved through an ambient Docker context.
        if self.docker_context.is_some() {
            return Err(invalid);
        }
        let executable = if let Some(path) = &self.path {
            // Relative and empty entries (e.g. the .NET SDK's literal
            // `~/.dotnet/tools`) are skipped, never resolved against cwd.
            let directories: Vec<_> = env::split_paths(path)
                .filter(|directory| directory.is_absolute())
                .collect();
            if directories.is_empty() {
                return Err(invalid);
            }
            let mut selected = None;
            for directory in directories {
                let candidate = directory.join("docker");
                // A dangling symlink is still an existing, unsafe first candidate.
                if candidate_exists(&candidate)? {
                    selected = Some(candidate);
                    break;
                }
            }
            selected.ok_or(invalid)?
        } else {
            #[cfg(target_os = "linux")]
            const FALLBACK: &[&str] = &["/usr/local/bin/docker", "/usr/bin/docker"];
            #[cfg(target_os = "macos")]
            const FALLBACK: &[&str] = &[
                "/usr/local/bin/docker",
                "/opt/homebrew/bin/docker",
                "/usr/bin/docker",
            ];
            let mut selected = None;
            for path in FALLBACK {
                let candidate = PathBuf::from(path);
                if candidate_exists(&candidate)? {
                    selected = Some(candidate);
                    break;
                }
            }
            selected.ok_or(invalid)?
        };
        let socket = if let Some(host) = &self.docker_host {
            let host = host.to_str().ok_or(invalid)?;
            PathBuf::from(host.strip_prefix("unix://").ok_or(invalid)?)
        } else {
            // Docker Desktop's own socket first: /var/run/docker.sock is only a
            // link to it, under root:daemon 0775 directories that fail trust.
            #[cfg(target_os = "macos")]
            let desktop = {
                let home = self.home.as_ref().ok_or(invalid)?;
                let home = PathBuf::from(home);
                if !home.is_absolute() {
                    return Err(invalid);
                }
                home.join(".docker/run/docker.sock")
            };
            #[cfg(target_os = "macos")]
            let preferred = candidate_exists(&desktop)?.then_some(desktop);
            #[cfg(target_os = "linux")]
            let preferred = None;
            match preferred {
                Some(socket) => socket,
                None => {
                    let standard = PathBuf::from("/var/run/docker.sock");
                    if !candidate_exists(&standard)? {
                        return Err(invalid);
                    }
                    standard
                }
            }
        };
        let config = match &self.docker_config {
            Some(explicit) => PathBuf::from(explicit),
            None => self.broker_config.clone().ok_or(invalid)?,
        };
        Ok(CandidateSelection {
            executable,
            socket,
            config,
        })
    }
}

enum GeneratedConfigWrite {
    Created(fs::File),
    Existing,
}

/// Create the private generated config once (0600, create-new). An existing
/// file is left untouched; validation then requires it to match exactly.
fn write_generated_config(directory: &Path, bytes: &[u8]) -> std::io::Result<GeneratedConfigWrite> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("config.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(GeneratedConfigWrite::Existing);
        }
        Err(error) => return Err(error),
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(GeneratedConfigWrite::Created(file))
}

#[cfg(test)]
fn write_protected_generated_config(
    gate: &TransitionGate,
    owner: &mut crate::worktree_trust::admission::BrokerControlOwner,
    required: &[PathBuf],
    directory: &Path,
    bytes: &[u8],
) -> Result<(), PreflightError> {
    let result = (|| {
        owner
            .authorize_generated_config(gate, required, directory, bytes)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let created = match write_generated_config(directory, bytes)
            .map_err(|_| PreflightError::InvalidSelection)?
        {
            GeneratedConfigWrite::Created(file) => Some(file),
            GeneratedConfigWrite::Existing => None,
        };
        owner
            .acknowledge_generated_config(gate, required, directory, created)
            .map_err(|_| PreflightError::WorktreeAdmission)
    })();
    if result.is_err() {
        owner.abandon_discovery();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    };

    #[test]
    fn protected_generated_config_writer_acknowledges_actual_create_or_existing_file() {
        use crate::{
            broker::state::{HostRunState, HostStateLayout},
            worktree_trust::admission::AdmissionTxn,
        };
        use std::os::unix::fs::DirBuilderExt;
        for mode in [
            "create",
            "existing",
            "existing-mismatch",
            "repeated-operation",
        ] {
            let existing = matches!(mode, "existing" | "existing-mismatch");
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().canonicalize().unwrap();
            let account = root.join("account");
            let home = root.join("home");
            let workspace = root.join("project");
            let mkdir = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            for path in [&account, &home, &workspace] {
                mkdir(path);
            }
            let layout = HostStateLayout::for_home(&home);
            let config = layout.config.clone();
            let file = config.join("config.json");
            let bytes =
                super::super::managed::desktop_plugin_config(&root.join("cli-plugins")).unwrap();
            if existing {
                mkdir(config.parent().unwrap());
                mkdir(&config);
                fs::write(
                    &file,
                    if mode == "existing-mismatch" {
                        b"{}".as_slice()
                    } else {
                        &bytes
                    },
                )
                .unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let gate = TransitionGate::active_fixture(&account).unwrap();
            let mut owner = AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_broker_controls(&layout.controls())
                .unwrap();
            let state =
                HostRunState::provision_active(&home, &workspace, &gate, &mut owner).unwrap();
            owner.begin_discovery(&gate).unwrap();
            owner.consume_discovery_validation(&gate).unwrap();
            let required = [state.config.clone(), file.clone()];
            owner.bind_discovery_controls(&gate, &required).unwrap();
            let prior = fs::metadata(&file).ok();
            let result = write_protected_generated_config(
                &gate,
                &mut owner,
                &required,
                &state.config,
                &bytes,
            );
            if mode == "existing-mismatch" {
                assert!(result.is_err());
                assert_eq!(fs::read(&file).unwrap(), b"{}");
                assert!(
                    write_protected_generated_config(
                        &gate,
                        &mut owner,
                        &required,
                        &state.config,
                        b"{}"
                    )
                    .is_err()
                );
                assert!(owner.mark_discovered(&gate, &required).is_err());
                assert!(owner.finish_provision_only().is_err());
                assert!(owner.finish_discovery_only().is_err());
                continue;
            }
            result.expect("actual protected generated config operation");
            assert_eq!(fs::read(&file).unwrap(), bytes);
            let after = fs::metadata(&file).unwrap();
            assert_eq!(after.permissions().mode() & 0o777, 0o600);
            if let Some(before) = prior {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(
                    (
                        before.dev(),
                        before.ino(),
                        before.mtime(),
                        before.mtime_nsec()
                    ),
                    (after.dev(), after.ino(), after.mtime(), after.mtime_nsec())
                );
            }
            owner.verify_discovery(&gate, &required).unwrap();
            assert!(owner.finish_provision_only().is_err());
            assert!(owner.finish_discovery_only().is_err());
            if mode == "repeated-operation" {
                assert!(
                    write_protected_generated_config(
                        &gate,
                        &mut owner,
                        &required,
                        &state.config,
                        &bytes
                    )
                    .is_err()
                );
                assert!(owner.mark_discovered(&gate, &required).is_err());
                assert!(owner.finish_discovery_only().is_err());
                continue;
            }
            owner.mark_discovered(&gate, &required).unwrap();
            let claim = owner.publish_materialized(&gate).unwrap();
            let record: serde_json::Value = serde_json::from_slice(
                &fs::read(
                    account
                        .join(".pithos-worktree-admission-v1/registry/uses")
                        .join(claim),
                )
                .unwrap(),
            )
            .unwrap();
            use std::os::unix::fs::MetadataExt;
            let route = record["controls"]
                .as_array()
                .unwrap()
                .iter()
                .find(|control| control["named"]["path"].as_str() == file.to_str())
                .expect("exact generated file is in the projection");
            assert_eq!(route["named"], route["resolved"]);
            assert_eq!(route["named"]["missing"], 0);
            assert_eq!(route["named"]["identities"][0]["dev"], after.dev());
            assert_eq!(route["named"]["identities"][0]["ino"], after.ino());
            assert_eq!(
                owner.finish_preparation_only(&gate).unwrap(),
                crate::worktree_trust::admission::SettlementOutcome::Settled
            );
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
    }

    #[test]
    fn generated_config_write_reports_created_file_and_does_not_adopt_existing_as_new() {
        use std::os::unix::fs::MetadataExt;
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().canonicalize().unwrap();
        let bytes = b"{\"cliPluginsExtraDirs\":[\"/fixture/cli-plugins\"]}";
        let created = match write_generated_config(&config, bytes).unwrap() {
            GeneratedConfigWrite::Created(file) => file,
            GeneratedConfigWrite::Existing => {
                panic!("actual exclusive creation must return its file handle")
            }
        };
        let path = config.join("config.json");
        let original = created.metadata().unwrap();
        assert_eq!(
            (original.dev(), original.ino()),
            (
                fs::metadata(&path).unwrap().dev(),
                fs::metadata(&path).unwrap().ino()
            )
        );
        assert_eq!(original.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(matches!(
            write_generated_config(&config, b"other").unwrap(),
            GeneratedConfigWrite::Existing
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::metadata(&path).unwrap().ino(), original.ino());
    }

    #[test]
    fn desktop_candidate_controls_accept_regular_or_absent_plugin_leaf_not_aliases() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let executable = bin.join("docker");
        fs::write(&executable, b"fixture").unwrap();
        let plugins = root.join("cli-plugins");
        let leaf = plugins.join("docker-buildx");
        let absent = desktop_control_names(&executable).unwrap();
        assert!(absent.contains(&plugins) && absent.contains(&leaf));
        assert!(!plugins.exists());
        fs::create_dir(&plugins).unwrap();
        fs::write(&leaf, b"fixture").unwrap();
        assert_eq!(desktop_control_names(&executable).unwrap(), absent);
        fs::remove_file(&leaf).unwrap();
        let actual_plugins = root.join("actual-plugins");
        fs::rename(&plugins, &actual_plugins).unwrap();
        symlink(&actual_plugins, &plugins).unwrap();
        let actual_leaf = actual_plugins.join("docker-buildx");
        fs::write(&actual_leaf, b"fixture").unwrap();
        let aliased_dir = desktop_control_names(&executable).unwrap();
        for name in [&plugins, &leaf, &actual_plugins, &actual_leaf] {
            assert!(aliased_dir.contains(name));
        }
        fs::remove_file(&actual_leaf).unwrap();
        let intermediate = root.join("intermediate-buildx");
        symlink(&executable, &intermediate).unwrap();
        symlink(&intermediate, &actual_leaf).unwrap();
        assert!(
            desktop_control_names(&executable).is_err(),
            "unsupported plugin leaf aliases must refuse during planning"
        );
    }

    #[test]
    fn managed_candidate_names_keep_supplied_routes_before_state_creation() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let bin = root.join("bin");
        let later = root.join("later");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&later).unwrap();
        let executable = root.join("docker-real");
        fs::write(&executable, b"#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&executable, bin.join("docker")).unwrap();
        symlink(&executable, later.join("docker")).unwrap();
        let socket = root.join("socket-real");
        let _listener = UnixListener::bind(&socket).unwrap();
        let named_socket = root.join("selected.sock");
        symlink(&socket, &named_socket).unwrap();
        let config = root.join(".pithos-broker/config");
        let snapshot = HostDockerSnapshot {
            path: Some(env::join_paths([&bin, &later]).unwrap()),
            docker_host: Some(format!("unix://{}", named_socket.display()).into()),
            broker_config: Some(config.clone()),
            ..Default::default()
        };
        let names = snapshot
            .select_names()
            .expect("read-only selection of supplied names before provisioning");
        assert_eq!(
            names,
            CandidateSelection {
                executable: bin.join("docker"),
                socket: named_socket,
                config: config.clone()
            }
        );
        assert!(!config.parent().unwrap().exists());
        fs::remove_file(bin.join("docker")).unwrap();
        assert_ne!(
            snapshot.select_names().unwrap(),
            names,
            "reselection must expose a changed first PATH candidate even if both resolve to one executable"
        );
        assert!(!config.parent().unwrap().exists());
    }
}
