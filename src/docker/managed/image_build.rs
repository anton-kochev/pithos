//! Guarded host-owned build; never a launch token or daemon-side cancellation claim.
mod app_snapshot;
#[cfg(test)]
mod fixture_client;
#[cfg(test)]
pub(super) use fixture_client::{
    FixtureBuildFlight, after_fixture_client_barrier, fail_fixture_client_setup,
    settle_fixture_app_build, start_fixture_app_build,
};

use super::{BuildStep, ImmutableImageId, ManagedDocker, PreflightError, image_cache};
use crate::{
    docker::HostIdentity,
    dockerfile, embed,
    lifecycle::{CapturedOutput, Outcome},
};
use saphyr::YamlOwned;
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

/// A project app build request. Paths are workspace-relative. The broker
/// stages the context before Docker applies ignore rules: at most 1 GiB of
/// payloads, 100,000 entries, 64 levels below the context root, and 1 MiB per
/// Dockerfile or active ignore file. Hardlinks and special files are refused.
/// Context symlinks must have relative targets without parent components.
pub struct AppBuild<'a> {
    pub workspace: &'a Path,
    pub run_id: &'a str,
    pub app: &'a str,
    pub dockerfile: &'a str,
    pub context: &'a str,
}

fn trusted_directory(path: &Path, private: bool) -> Result<(), PreflightError> {
    let invalid = |_| PreflightError::InvalidSelection;
    // Canonical equality rejects lexical aliases and symlinks in any component.
    if !path.is_absolute() || fs::canonicalize(path).map_err(invalid)? != path {
        return Err(PreflightError::InvalidSelection);
    }
    // SAFETY: scalar process query with no pointers or failure sentinel.
    let uid = unsafe { libc::geteuid() };
    for ancestor in path.ancestors() {
        let meta = fs::symlink_metadata(ancestor).map_err(invalid)?;
        let sticky_root = ancestor != path && meta.uid() == 0 && meta.mode() & 0o1000 != 0;
        if !meta.is_dir()
            || ![0, uid].contains(&meta.uid())
            || (meta.mode() & 0o022 != 0 && !sticky_root)
            || (ancestor == path
                && (meta.uid() != uid || (private && meta.mode() & 0o777 != 0o700)))
        {
            return Err(PreflightError::InvalidSelection);
        }
    }
    Ok(())
}

fn private_root<'a>(root: &'a Path, workspace: &Path) -> Result<&'a Path, PreflightError> {
    trusted_directory(workspace, false)?;
    trusted_directory(root, true)?;
    let overlaps = |parent, child| {
        crate::docker::workspace::covers(parent, child)
            .map_err(|_| PreflightError::InvalidSelection)
    };
    if overlaps(workspace, root)? || overlaps(root, workspace)? {
        return Err(PreflightError::InvalidSelection);
    }
    Ok(root)
}

fn read_iid(path: &Path) -> Result<ImmutableImageId, PreflightError> {
    let invalid = |_| PreflightError::InvalidResponse;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(invalid)?;
    let before = file.metadata().map_err(invalid)?;
    // SAFETY: scalar process query with no pointers or failure sentinel.
    if !before.is_file()
        // The builder replaces the file under umask 022; the 0700 stage dir
        // keeps it private. Reject only writable-by-others.
        || before.mode() & 0o022 != 0
        || before.nlink() != 1
        || before.uid() != unsafe { libc::geteuid() }
        || before.len() > 72
    {
        return Err(PreflightError::InvalidResponse);
    }
    let mut bytes = Vec::new();
    file.take(73).read_to_end(&mut bytes).map_err(invalid)?;
    let after = fs::symlink_metadata(path).map_err(invalid)?;
    if after.dev() != before.dev()
        || after.ino() != before.ino()
        || after.nlink() != 1
        || after.mode() != before.mode()
        || bytes.len() > 72
    {
        return Err(PreflightError::InvalidResponse);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| PreflightError::InvalidResponse)?;
    ImmutableImageId::new(text.strip_suffix('\n').unwrap_or(text))
        .map_err(|_| PreflightError::InvalidResponse)
}

pub(super) fn ensure(
    docker: &mut ManagedDocker,
    yaml: &YamlOwned,
    pithos: &[u8],
    identity: HostIdentity,
    workspace: &Path,
    staging_root: &Path,
    client: crate::browser::BrowserClientLayer,
) -> Result<ImmutableImageId, PreflightError> {
    #[cfg(test)]
    check_fixture_build_lane(docker)?;
    // Validate input, identity, and staging before ANY Docker query or filesystem write.
    let parsed = crate::config::load(pithos).map_err(|_| PreflightError::InvalidInput)?;
    if &parsed != yaml {
        return Err(PreflightError::InvalidInput);
    }
    if HostIdentity::effective().ok() != Some(identity) {
        return Err(PreflightError::InvalidInput);
    }
    let root = private_root(staging_root, workspace)?;
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    refresh_base(docker, root)?;
    let (cached, base) = image_cache::resolve_with_base(docker, yaml, pithos, identity, client)?;
    if let Some(id) = cached {
        return Ok(id);
    }
    let hash = image_cache::fingerprint_with_browser(yaml, pithos, identity, &base, client)?;
    if docker.has_child() {
        return Err(PreflightError::ChildPending);
    }
    let stage = Stage::new(root)?;
    embed::extract_with_identity_to(&stage.context).map_err(|_| PreflightError::Unavailable)?;
    // The emitted client layer copies these; its text names their fingerprint.
    if client == crate::browser::BrowserClientLayer::Included {
        crate::browser::assets::extract_to(&stage.context)
            .map_err(|_| PreflightError::Unavailable)?;
    }
    let emitted = dockerfile::emit_with_identity_and_browser(&parsed, identity, client);
    // Name the base by tag: BuildKit cannot build `FROM sha256:<id>`. The pin
    // is enforced by the unchanged tag ID and the built image's layer chain.
    if !emitted.contains(&format!("FROM {} AS base", crate::docker::BASE_IMAGE_REF)) {
        return Err(PreflightError::Unsupported);
    }
    let dockerfile = stage.context.join("Dockerfile");
    fs::write(&dockerfile, emitted).map_err(|_| PreflightError::Unavailable)?;
    let iid = stage.context.join("image.iid");
    run_build(
        docker,
        stage,
        &dockerfile,
        &iid,
        &[format!("{}={hash}", image_cache::LABEL_KEY)],
        &format!("pithos-broker-identity:{hash}"),
        // Recheck the exact tag after staging, immediately before the CLI.
        |docker| {
            if image_cache::inspect_base(docker)? != base {
                return Err(PreflightError::Changed);
            }
            Ok(())
        },
        |docker, built| {
            image_cache::verify_candidate(docker, built, identity, &hash)?;
            image_cache::verify_layered_on(docker, built, &base)?;
            if image_cache::inspect_base(docker)? != base {
                return Err(PreflightError::Changed);
            }
            Ok(())
        },
    )
}

/// Resolve or build the identity Chromium sidecar image. Its Dockerfile pins
/// its own base by digest; the result is bound by label and the exact account.
pub(super) fn ensure_browser(
    docker: &mut ManagedDocker,
    identity: HostIdentity,
    workspace: &Path,
    staging_root: &Path,
) -> Result<ImmutableImageId, PreflightError> {
    #[cfg(test)]
    check_fixture_build_lane(docker)?;
    if HostIdentity::effective().ok() != Some(identity) {
        return Err(PreflightError::InvalidInput);
    }
    let root = private_root(staging_root, workspace)?;
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    let hash = crate::browser::assets::fingerprint_with_identity(identity);
    if let Some(id) = image_cache::resolve_browser(docker, identity, &hash)? {
        return Ok(id);
    }
    if docker.has_child() {
        return Err(PreflightError::ChildPending);
    }
    let stage = Stage::new(root)?;
    crate::browser::assets::extract_with_identity_to(&stage.context, identity)
        .map_err(|_| PreflightError::Unavailable)?;
    let dockerfile = stage.context.join("browser/runtime/Dockerfile");
    let iid = stage.context.join("image.iid");
    run_build(
        docker,
        stage,
        &dockerfile,
        &iid,
        &[format!("{}={hash}", image_cache::BROWSER_LABEL_KEY)],
        &format!("pithos-broker-browser:{hash}"),
        |_| Ok(()),
        |docker, built| image_cache::verify_browser_candidate(docker, built, identity, &hash),
    )
}

/// Refresh only in build preparation, never in the read-only cache resolver.
fn refresh_base(docker: &mut ManagedDocker, root: &Path) -> Result<(), PreflightError> {
    use crate::docker::image::{BASE_IMAGE_REF, BASE_PROVENANCE, BaseProvenance};
    // Only a successful bounded listing can establish absence. Inspect/query
    // failures also include daemon and timeout errors, not just missing tags.
    let listed = docker.query(&[
        "image",
        "ls",
        "--filter",
        &format!("reference={BASE_IMAGE_REF}"),
        "--format",
        "{{json .ID}}",
        "--no-trunc",
    ])?;
    let existing = if listed.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        Some(image_cache::inspect_base(docker)?)
    };
    if existing.is_some() {
        let bytes = match docker.query(&[
            "image",
            "inspect",
            "--format",
            BASE_PROVENANCE,
            BASE_IMAGE_REF,
        ]) {
            Ok(bytes) => bytes,
            Err(PreflightError::Unavailable)
                if !docker.has_child() && !docker.work_shutdown.is_requested() =>
            {
                eprintln!("warning: cannot determine base-image provenance; preserving local base");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        match serde_json::from_slice::<BaseProvenance>(&bytes) {
            Ok(info) if !info.is_local() => {}
            Ok(_) => return Ok(()),
            Err(_) => {
                eprintln!("warning: cannot determine base-image provenance; preserving local base");
                return Ok(());
            }
        }
    }
    if docker.has_child() {
        return Err(PreflightError::ChildPending);
    }
    let stage = Stage::new(root)?;
    match fs::read(docker.config.resolved.join("config.json")) {
        Ok(bytes) => fs::write(stage.config.join("config.json"), bytes)
            .map_err(|_| PreflightError::Unavailable)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(PreflightError::Unavailable),
    }
    docker.check_selection()?;
    let mut command = Command::new(&docker.executable.resolved);
    command
        .env_clear()
        .env("DOCKER_CLI_TELEMETRY_OPTOUT", "1")
        .current_dir(&stage.config)
        .arg("--host")
        .arg(&docker.endpoint)
        .arg("--config")
        .arg(&stage.config)
        .args(["pull", "--quiet", BASE_IMAGE_REF]);
    docker.refresh_stage = Some(stage.dir);
    let report = docker.refresh_supervisor.execute(&mut command);
    if !docker.refresh_supervisor.is_in_flight() {
        docker.refresh_stage = None;
    }
    // Cancellation, retained ownership and changed selection cannot be converted
    // into an offline cache hit. The caller must still settle any owned child.
    docker.check_selection()?;
    if docker.has_child() || docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    let success = report.is_ok_and(|report| {
        matches!(report.outcome, Outcome::Exited(status) if status.success())
            && !report.signal_error
            && !report.wait_error
    });
    if !success {
        if existing.is_none() {
            eprintln!(
                "base-image pull failed; check network/auth for ghcr.io or run `pithos rebuild-base`"
            );
            return Err(PreflightError::Unavailable);
        }
        eprintln!("warning: base-image refresh failed; using cached base");
    }
    // Re-observe through the frozen daemon before hashing, even on fallback.
    image_cache::inspect_base(docker)?;
    Ok(())
}

/// Resolve or pull `postgres:<major.minor>`. The pull runs through the frozen
/// selection with a private config copy (the CLI writes into it), then the
/// result must resolve locally like a cache hit.
pub(super) fn ensure_postgres(
    docker: &mut ManagedDocker,
    version: &str,
    workspace: &Path,
    staging_root: &Path,
) -> Result<super::PostgresImage, PreflightError> {
    #[cfg(test)]
    check_fixture_build_lane(docker)?;
    let exact = version.split('.').count() == 2
        && version.split('.').all(|part| {
            !part.is_empty() && part.len() <= 4 && part.bytes().all(|b| b.is_ascii_digit())
        });
    if !exact {
        return Err(PreflightError::InvalidInput);
    }
    let root = private_root(staging_root, workspace)?;
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    let reference = format!("postgres:{version}");
    if let Some(image) = image_cache::resolve_postgres(docker, &reference)? {
        return Ok(image);
    }
    if docker.has_child() {
        return Err(PreflightError::ChildPending);
    }
    let stage = Stage::new(root)?;
    match fs::read(docker.config.resolved.join("config.json")) {
        Ok(bytes) => fs::write(stage.config.join("config.json"), bytes)
            .map_err(|_| PreflightError::Unavailable)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(PreflightError::Unavailable),
    }
    docker.check_selection()?;
    let mut command = Command::new(&docker.executable.resolved);
    command
        .env_clear()
        .env("DOCKER_CLI_TELEMETRY_OPTOUT", "1")
        .current_dir(&stage.config)
        .arg("--host")
        .arg(&docker.endpoint)
        .arg("--config")
        .arg(&stage.config)
        .args(["pull", "--quiet", &reference]);
    docker.build_stage = Some(stage.dir);
    let report = docker.build_supervisor.execute(&mut command);
    let result = (|| {
        let report = report.map_err(|_| PreflightError::Unavailable)?;
        docker.check_selection()?;
        if !matches!(report.outcome, Outcome::Exited(status) if status.success())
            || report.signal_error
            || report.wait_error
            || docker.work_shutdown.is_requested()
        {
            return Err(PreflightError::Unavailable);
        }
        image_cache::resolve_postgres(docker, &reference)?.ok_or(PreflightError::Unavailable)
    })();
    if !docker.build_supervisor.is_in_flight() {
        docker.build_stage = None;
    }
    result
}

const APP_RUN_LABEL: &str = "io.pithos.broker.app.run";
const APP_LOGICAL_LABEL: &str = "io.pithos.broker.app.logical";

/// Build a project app image. Everything is validated before any Docker
/// call; the result is labelled with the run and app and has no VOLUMEs.
pub(super) fn build_app(
    docker: &mut ManagedDocker,
    inputs: AppBuild<'_>,
    staging_root: &Path,
) -> Result<ImmutableImageId, PreflightError> {
    // Active build staging/control ownership is not qualified yet.
    if docker.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
        return Err(PreflightError::WorktreeAdmission);
    }
    #[cfg(test)]
    check_fixture_build_lane(docker)?;
    validate_app_request(&inputs)?;
    let root = private_root(staging_root, inputs.workspace)?;
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    if docker.has_child() {
        return Err(PreflightError::ChildPending);
    }
    let (labels, tag) = app_build_identity(&inputs);
    let stage = Stage::new(root)?;
    let dockerfile = app_snapshot::stage(
        &inputs,
        stage.dir.path(),
        &stage.context,
        &docker.work_shutdown,
    )?;
    // The iid is CLI output, not build input. In particular, a project may
    // already have an image.iid file in its context.
    let iid = stage.dir.path().join("image.iid");
    run_build(
        docker,
        stage,
        &dockerfile,
        &iid,
        &labels,
        &tag,
        |_| Ok(()),
        |docker, built| image_cache::verify_app(docker, built, inputs.run_id, inputs.app),
    )
}

fn app_build_identity(inputs: &AppBuild<'_>) -> ([String; 2], String) {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    for part in [inputs.run_id, inputs.app] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let suffix: String = hash.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let labels = [
        format!("{APP_RUN_LABEL}={}", inputs.run_id),
        format!("{APP_LOGICAL_LABEL}={}", inputs.app),
    ];
    (labels, format!("pithos-broker-app:{suffix}"))
}

fn validate_app_request(inputs: &AppBuild<'_>) -> Result<(), PreflightError> {
    if !crate::broker::app::valid_app_name(inputs.app)
        || inputs.run_id.is_empty()
        || inputs.run_id.len() > 64
        || !inputs
            .run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(PreflightError::InvalidInput);
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static AFTER_STAGE_RESERVATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_STAGE_COPY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn before_fixture_stage_copy(hook: impl FnOnce() + 'static) {
    AFTER_STAGE_RESERVATION.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(super) fn after_fixture_stage_copy(hook: impl FnOnce() + 'static) {
    AFTER_STAGE_COPY.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[allow(dead_code)]
pub(super) struct ActiveStageFailure {
    pub(super) error: PreflightError,
    pub(super) retained: Option<Box<crate::worktree_trust::admission::LocalStageOwner>>,
}
impl From<PreflightError> for ActiveStageFailure {
    fn from(error: PreflightError) -> Self {
        Self {
            error,
            retained: None,
        }
    }
}
impl std::fmt::Debug for ActiveStageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveStageFailure")
            .field("error", &self.error)
            .field("retained", &self.retained.is_some())
            .finish()
    }
}

/// Qualify the snapshot and its local controls independently of any builder.
/// Deliberately not used by build_app until the client and builder lifetimes
/// also have an owner. A successful snapshot grants no dispatch authority.
#[allow(dead_code)]
pub(super) fn stage_active_app_only(
    docker: &mut ManagedDocker,
    inputs: AppBuild<'_>,
    staging_root: &Path,
) -> Result<crate::worktree_trust::admission::LocalStageOwner, ActiveStageFailure> {
    stage_active_app(docker, inputs, staging_root).map(|(owner, _)| owner)
}

fn stage_active_app(
    docker: &mut ManagedDocker,
    inputs: AppBuild<'_>,
    staging_root: &Path,
) -> Result<(crate::worktree_trust::admission::LocalStageOwner, PathBuf), ActiveStageFailure> {
    use crate::worktree_trust::admission::{AdmissionTxn, SettlementOutcome};
    #[cfg(test)]
    check_fixture_build_lane(docker)?;
    let admission_error = |_| PreflightError::WorktreeAdmission;
    validate_app_request(&inputs)?;
    let root = private_root(staging_root, inputs.workspace)?;
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable.into());
    }
    if docker.has_child() {
        return Err(PreflightError::ChildPending.into());
    }
    // Use offline frozen names, not a preliminary Docker query. Protect the
    // actual stage location and selected controls before reading the frozen
    // configuration or creating any stage files.
    let controls = active_stage_controls(docker)?;
    let mut owner = AdmissionTxn::open_active(&docker.transition)
        .map_err(admission_error)?
        .reserve_local_app_stage(root, &controls)
        .map_err(admission_error)?;
    #[cfg(test)]
    if let Some(hook) = AFTER_STAGE_RESERVATION.take() {
        hook();
    }
    let staged = (|| {
        if docker.work_shutdown.is_requested() {
            return Err(PreflightError::Unavailable);
        }
        owner.verify_reserved().map_err(admission_error)?;
        docker.check_selection()?;
        private_root(root, inputs.workspace)?;
        let path = owner
            .create_stage_dir()
            .map_err(admission_error)?
            .to_owned();
        let context = path.join("context");
        let config = path.join("config");
        for directory in [&context, &path.join("buildx"), &config] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(directory)
                .map_err(|_| PreflightError::Unavailable)?;
        }
        owner.verify_stage().map_err(admission_error)?;
        let recipe = app_snapshot::stage(&inputs, &path, &context, &docker.work_shutdown)?;
        copy_active_stage_config(docker, &config)?;
        #[cfg(test)]
        if let Some(hook) = AFTER_STAGE_COPY.take() {
            hook();
        }
        docker.check_selection()?;
        owner.verify_stage().map_err(admission_error)?;
        if docker.work_shutdown.is_requested() {
            return Err(PreflightError::Unavailable);
        }
        Ok(recipe)
    })();
    match staged {
        Ok(recipe) => Ok((owner, recipe)),
        Err(error) => {
            // This owner never dispatched a client. Explicitly close its one
            // local stage, or retain the durable debt on any uncertain cleanup.
            match owner.finish_staging() {
                Ok(SettlementOutcome::Settled) => Err(error.into()),
                Ok(SettlementOutcome::ReceiptCleanupPending) => {
                    Err(PreflightError::WorktreeAdmission.into())
                }
                // Registry contention or a durability failure can clear later.
                // Preserve this exact owner's positive local evidence rather than
                // forcing recovery to infer a closure it cannot prove.
                Err(_) => Err(ActiveStageFailure {
                    error: PreflightError::WorktreeAdmission,
                    retained: Some(Box::new(owner)),
                }),
            }
        }
    }
}

// Even after local handles settle, the fixture owns the shared build
// supervisor's lane until its exact stage settlement is acknowledged.
#[cfg(test)]
fn check_fixture_build_lane(docker: &ManagedDocker) -> Result<(), PreflightError> {
    if docker.fixture_build.is_some() {
        return Err(PreflightError::ChildPending);
    }
    Ok(())
}

fn active_stage_controls(docker: &ManagedDocker) -> Result<Vec<PathBuf>, PreflightError> {
    let invalid = |_| PreflightError::WorktreeAdmission;
    let mut controls = crate::web_search::dynamic_control_paths().map_err(invalid)?;
    for path in [&docker.executable, &docker.socket, &docker.config] {
        controls.extend([path.supplied.clone(), path.resolved.clone()]);
    }
    controls.extend([
        docker.config.supplied.join("config.json"),
        docker.config.resolved.join("config.json"),
        std::env::current_exe().map_err(invalid)?,
    ]);
    // check_selection may validate Desktop's buildx location. Protect the
    // offline naming route (including an absent plugin) before that lookup.
    if cfg!(target_os = "macos") {
        let dir = docker
            .executable
            .resolved
            .parent()
            .and_then(Path::parent)
            .ok_or(PreflightError::InvalidSelection)?
            .join("cli-plugins");
        controls.extend([dir.join("docker-buildx"), dir]);
    }
    controls.sort();
    controls.dedup();
    Ok(controls)
}

fn copy_active_stage_config(
    docker: &ManagedDocker,
    destination: &Path,
) -> Result<(), PreflightError> {
    use sha2::Digest as _;
    let Some(frozen) = &docker.config_file else {
        return Ok(());
    };
    let invalid = |_| PreflightError::InvalidSelection;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(docker.config.resolved.join("config.json"))
        .map_err(invalid)?;
    if !super::same_metadata(&frozen.metadata, &file.metadata().map_err(invalid)?) {
        return Err(PreflightError::Changed);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(invalid)?;
    let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
    if bytes.len() > 65536
        || digest != frozen.digest
        || !super::same_metadata(&frozen.metadata, &file.metadata().map_err(invalid)?)
    {
        return Err(PreflightError::Changed);
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination.join("config.json"))
        .and_then(|mut file| file.write_all(&bytes))
        .map_err(|_| PreflightError::Unavailable)
}

/// A private 0700 stage. Only `context` is uploaded; buildx keeps its state
/// in `buildx`. The CLI gets `config`, a private copy of the frozen client
/// config: after a registry pull it writes (e.g. `.token_seed`) into it.
struct Stage {
    dir: tempfile::TempDir,
    context: PathBuf,
    config: PathBuf,
}
impl Stage {
    fn new(root: &Path) -> Result<Self, PreflightError> {
        let dir = tempfile::Builder::new()
            .prefix("pithos-image-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)
            .map_err(|_| PreflightError::Unavailable)?;
        let meta = fs::symlink_metadata(dir.path()).map_err(|_| PreflightError::Unavailable)?;
        // SAFETY: scalar process query with no pointers or failure sentinel.
        if !meta.is_dir()
            || meta.mode() & 0o777 != 0o700
            || meta.uid() != unsafe { libc::geteuid() }
        {
            return Err(PreflightError::InvalidSelection);
        }
        let context = dir.path().join("context");
        let buildx = dir.path().join("buildx");
        let config = dir.path().join("config");
        for path in [&context, &buildx, &config] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|_| PreflightError::Unavailable)?;
        }
        Ok(Self {
            dir,
            context,
            config,
        })
    }
}

/// One builder-neutral build through the frozen selection. `before` runs
/// right before the CLI starts; `verify` must prove the built ID before it is
/// returned. The stage is retained while the supervisor may own a child.
#[allow(clippy::too_many_arguments)]
fn run_build(
    docker: &mut ManagedDocker,
    stage: Stage,
    dockerfile: &Path,
    iid: &Path,
    labels: &[String],
    tag: &str,
    before: impl FnOnce(&mut ManagedDocker) -> Result<(), PreflightError>,
    verify: impl FnOnce(&mut ManagedDocker, &ImmutableImageId) -> Result<(), PreflightError>,
) -> Result<ImmutableImageId, PreflightError> {
    #[cfg(test)]
    check_fixture_build_lane(docker)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(iid)
        .map_err(|_| PreflightError::Unavailable)?;
    drop(file);
    if docker.work_shutdown.is_requested() {
        return Err(PreflightError::Unavailable);
    }
    before(docker)?;
    // Same content as the frozen config; check_selection proves it unchanged.
    match fs::read(docker.config.resolved.join("config.json")) {
        Ok(bytes) => fs::write(stage.config.join("config.json"), bytes)
            .map_err(|_| PreflightError::Unavailable)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(PreflightError::Unavailable),
    }
    docker.check_selection()?;
    let mut command = build_command(docker, stage.dir.path(), dockerfile, iid, labels, tag);
    docker.build_stage = Some(stage.dir);
    let report = docker.build_supervisor.execute(&mut command);
    let result = (|| {
        let report = report.map_err(|_| PreflightError::Unavailable)?;
        docker.check_selection()?;
        if report.signal_error || report.wait_error || docker.work_shutdown.is_requested() {
            return Err(PreflightError::Unavailable);
        }
        match report.outcome {
            Outcome::Exited(status) if status.success() => {}
            Outcome::Exited(_) => {
                return Err(PreflightError::BuildFailed(failed_step(
                    &report.stderr,
                    dockerfile,
                )));
            }
            _ => return Err(PreflightError::Unavailable),
        }
        let built = read_iid(iid)?;
        verify(docker, &built)?;
        Ok(built)
    })();
    if !docker.build_supervisor.is_in_flight() {
        docker.build_stage = None;
    }
    result
}

fn build_command(
    docker: &ManagedDocker,
    stage: &Path,
    dockerfile: &Path,
    iid: &Path,
    labels: &[String],
    tag: &str,
) -> Command {
    let config = stage.join("config");
    let mut command = Command::new(&docker.executable.resolved);
    command
        .env_clear()
        .env("BUILDX_CONFIG", stage.join("buildx"))
        // Plain image, no provenance/SBOM manifests, no CLI telemetry.
        .env("BUILDX_NO_DEFAULT_ATTESTATIONS", "1")
        .env("DOCKER_CLI_TELEMETRY_OPTOUT", "1")
        .current_dir(&config)
        .arg("--host")
        .arg(&docker.endpoint)
        .arg("--config")
        .arg(&config)
        // Builder-neutral flags only: without buildx, Docker falls back to the
        // legacy builder, which rejects BuildKit-only flags.
        .arg("build")
        // Quiet keeps a failure's step summary small enough to be captured.
        .arg("-q")
        .arg("--pull=false")
        .arg("-f")
        .arg(dockerfile);
    for label in labels {
        command.arg("--label").arg(label);
    }
    command
        // The containerd image store drops unnamed build results.
        .arg("--tag")
        .arg(tag)
        .arg("--iidfile")
        .arg(iid)
        .arg(stage.join("context"));
    command
}

/// The kind of Dockerfile step a failed build stopped at. Reads only the
/// step's line number from stderr; neither stderr nor the step text is kept.
fn failed_step(stderr: &CapturedOutput, dockerfile: &Path) -> BuildStep {
    if stderr.read_error {
        return BuildStep::Unknown;
    }
    step_at(stderr.raw_bytes(), dockerfile)
}

fn step_at(stderr: &[u8], dockerfile: &Path) -> BuildStep {
    let Some(line) = dockerfile
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| failed_line(stderr, name))
    else {
        return BuildStep::Unknown;
    };
    fs::read_to_string(dockerfile)
        .ok()
        .and_then(|text| text.lines().nth(line - 1).map(classify))
        .unwrap_or(BuildStep::Unknown)
}

/// 1-based line from the `<file name>:<N>` header of a quiet build's summary.
fn failed_line(stderr: &[u8], file_name: &str) -> Option<usize> {
    String::from_utf8_lossy(stderr).lines().find_map(|line| {
        let number = line.trim().strip_prefix(file_name)?.strip_prefix(':')?;
        if !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        number.parse().ok().filter(|&n| n > 0)
    })
}

/// Fixed label for one Dockerfile line; the first matching rule wins.
fn classify(line: &str) -> BuildStep {
    let trimmed = line.trim();
    if trimmed.starts_with("FROM ")
        || (trimmed.starts_with("RUN bun -e ") && line.contains("markAsUncloneable"))
    {
        BuildStep::BaseImage
    } else if line.contains("/opt/pi-patches") {
        BuildStep::PiPatches
    } else if line.contains("pi-coding-agent") {
        BuildStep::PiInstall
    } else if line.contains("-install.sh") {
        BuildStep::Toolchain
    } else if line.contains("identity-image.py") || line.contains("identity_image.py") {
        BuildStep::Account
    } else if line.contains("pithos-browser") || line.contains("playwright") {
        BuildStep::Browser
    } else if trimmed.starts_with("RUN apt-get") {
        BuildStep::Packages
    } else {
        BuildStep::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_maps_emitted_steps_to_fixed_labels() {
        // Arrange
        let cases = [
            (
                "FROM ghcr.io/anton-kochev/pithos:base AS base",
                BuildStep::BaseImage,
            ),
            (
                "RUN bun -e 'import wt from \"node:worker_threads\"; process.exit(typeof wt.markAsUncloneable === \"function\" ? 0 : 1)' || (echo \"Pithos needs Bun with native markAsUncloneable\" >&2; exit 1)",
                BuildStep::BaseImage,
            ),
            (
                "RUN set -e; for p in /opt/pi-patches/*.mjs; do node \"$p\"; done",
                BuildStep::PiPatches,
            ),
            ("COPY pi-patches/ /opt/pi-patches/", BuildStep::PiPatches),
            (
                "RUN npm install -g @earendil-works/pi-coding-agent@0.99.1",
                BuildStep::PiInstall,
            ),
            (
                "RUN /usr/local/bin/dotnet-install.sh 10.0.102",
                BuildStep::Toolchain,
            ),
            ("RUN python3 /tmp/identity-image.py pi", BuildStep::Account),
            (
                "COPY browser/client/ /opt/pithos-browser/client/",
                BuildStep::Browser,
            ),
            (
                "RUN apt-get update && apt-get install -y git",
                BuildStep::Packages,
            ),
            (
                "COPY entrypoint.sh /usr/local/bin/entrypoint.sh",
                BuildStep::Other,
            ),
        ];

        for (line, expected) in cases {
            // Act
            let step = classify(line);

            // Assert
            assert_eq!(step, expected, "{line}");
        }
    }

    #[test]
    fn failed_line_reads_the_quiet_build_summary_header() {
        // Arrange
        let stderr = b"Dockerfile:3\n--------------------\n   1 |     FROM ghcr.io/anton-kochev/pithos:base AS base\n   3 | >>> RUN set -e; for p in /opt/pi-patches/*.mjs; do ...\n--------------------\nERROR: failed to build: failed to solve: process \"/bin/sh -c ...\" did not complete successfully: exit code: 1\n";

        // Act
        let line = failed_line(stderr, "Dockerfile");

        // Assert
        assert_eq!(line, Some(3));
    }

    #[test]
    fn failed_line_rejects_output_without_a_header() {
        // Arrange
        let cases: [&[u8]; 4] = [
            b"ERROR: failed to solve: exit code: 1\n",
            b"Dockerfile:\n",
            b"Dockerfile:0\n",
            b"Other.Dockerfile:3x\n",
        ];

        for stderr in cases {
            // Act
            let line = failed_line(stderr, "Dockerfile");

            // Assert
            assert_eq!(line, None);
        }
    }

    #[test]
    fn step_at_classifies_the_line_the_summary_names() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let dockerfile = dir.path().join("Dockerfile");
        let yaml = crate::config::load(b"toolchains: {}\npi:\n  version: \"0.99.1\"\n").unwrap();
        let text = dockerfile::emit(&yaml);
        fs::write(&dockerfile, &text).expect("write");
        let line_of = |needle: &str| {
            text.lines()
                .position(|line| line.contains(needle))
                .expect("emitted line")
                + 1
        };
        let summary = |line: usize| format!("Dockerfile:{line}\nERROR: failed to build\n");

        // Act
        let patch = step_at(
            summary(line_of("for p in /opt/pi-patches")).as_bytes(),
            &dockerfile,
        );
        let install = step_at(summary(line_of("npm install")).as_bytes(), &dockerfile);
        let past_end = step_at(summary(10_000).as_bytes(), &dockerfile);
        let unmatched = step_at(b"ERROR: failed to build\n", &dockerfile);

        // Assert
        assert_eq!(patch, BuildStep::PiPatches);
        assert_eq!(install, BuildStep::PiInstall);
        assert_eq!(past_end, BuildStep::Unknown);
        assert_eq!(unmatched, BuildStep::Unknown);
    }

    #[test]
    fn failed_step_is_unknown_without_readable_stderr() {
        // Arrange
        let mut stderr = CapturedOutput::default();
        stderr.read_error = true;

        // Act
        let step = failed_step(&stderr, Path::new("/nonexistent/Dockerfile"));

        // Assert
        assert_eq!(step, BuildStep::Unknown);
    }
}
