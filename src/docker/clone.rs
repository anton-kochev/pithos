//! Per-run isolated Git clones (`--clone`) for parallel agents and host safety.
//!
//! Each `--clone` launch clones the project into a labeled per-run Docker
//! volume (`pithos-clone-<project>-<id>`) on a unique branch
//! (`pithos-clone-<id>`). A short-lived `--network none` init helper clones
//! from a read-only source mount before Pi starts, so Pi never mounts the
//! host checkout or primary `.git`. A host-side lease file
//! (`~/.pithos-clones/<project>/<id>/lease.json`) records the owning PID and
//! trusted `base_sha` so `pithos clean` skips active runs and exports leftovers
//! without trusting any metadata stored inside the clone volume.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde::{Deserialize, Serialize};

use super::workspace;

pub const SOURCE_TARGET: &str = "/run/pithos-source";
pub const EXPORT_TARGET: &str = "/run/pithos-export";
pub const SESSIONS_TARGET: &str = "/run/pithos-sessions";
pub const EXPORT_ROOT_DIR: &str = ".pithos-clones";
pub const LEASE_FILE: &str = "lease.json";

pub const CLONE_LABEL: &str = "dev.pithos.clone";
pub const PROJECT_LABEL: &str = "dev.pithos.project";
pub const ID_LABEL: &str = "dev.pithos.clone-id";
pub const WORKSPACE_LABEL: &str = "dev.pithos.clone-workspace";
pub const IMAGE_LABEL: &str = "dev.pithos.clone-image";

const INIT_SCRIPT: &str = include_str!("clone_init.py");
const EXPORT_SCRIPT: &str = include_str!("clone_export.py");
const PYTHON: &str = "/usr/bin/python3";

/// Where a `--clone` workspace comes from. Structured as an enum so future
/// increments can add remote sources without changing the clone lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneSource<'a> {
    /// A local Git checkout (primary or trusted linked worktree), mounted `:ro`.
    Local {
        checkout: &'a Path,
        shared_git: Option<&'a Path>,
    },
}

/// Resolved local Git checkout ready to borrow as a [`CloneSource::Local`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCheckout {
    pub checkout: PathBuf,
    pub shared_git: Option<PathBuf>,
}

impl LocalCheckout {
    pub fn as_source(&self) -> CloneSource<'_> {
        CloneSource::Local {
            checkout: &self.checkout,
            shared_git: self.shared_git.as_deref(),
        }
    }
}

/// Active clone identifiers passed into `docker run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloneMount<'a> {
    pub id: &'a str,
    pub volume: &'a str,
}

/// Host-owned lease & metadata written to `~/.pithos-clones/<project>/<id>/lease.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloneLease {
    pub pid: u32,
    pub volume: String,
    pub project: String,
    pub id: String,
    pub workspace: String,
    pub base_sha: Option<String>,
}

/// A labeled leftover clone volume discovered by `pithos clean`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneVolume {
    pub name: String,
    pub project: String,
    pub id: String,
    pub workspace: String,
    pub image: String,
}

/// Export outcome for a completed or leftover clone volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneExport {
    pub id: String,
    pub base_sha: String,
    pub branch: String,
    pub has_head_commits: bool,
    pub exported_refs: Vec<String>,
    pub commit_count: usize,
    pub bundle_path: Option<PathBuf>,
    pub patch_path: Option<PathBuf>,
}

impl CloneExport {
    pub fn has_artifacts(&self) -> bool {
        self.bundle_path.is_some() || self.patch_path.is_some()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CloneError {
    #[error("{0}")]
    InvalidSource(String),
    #[error(transparent)]
    Workspace(#[from] workspace::WorkspacePathError),
    #[error("clone: {0}")]
    Io(#[from] io::Error),
    #[error("clone: {0}")]
    Failed(String),
}

/// Generate an 8-character lowercase hex clone ID.
pub fn generate_clone_id() -> io::Result<String> {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("clone ID randomness unavailable"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn is_valid_clone_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A full commit ID: 40 hex digits for SHA-1 repositories, 64 for SHA-256.
pub fn is_valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn volume_name(project: &str, id: &str) -> String {
    format!("pithos-clone-{project}-{id}")
}

pub fn branch_name(id: &str) -> String {
    format!("pithos-clone-{id}")
}

pub fn container_name(project: &str, id: &str) -> String {
    format!("pithos-{project}-clone-{id}")
}

pub fn holder_name(project: &str, id: &str) -> String {
    format!("pithos-{project}-clone-{id}-net")
}

pub fn session_name(id: &str) -> String {
    format!("clone-{id}")
}

fn host_home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("clone export needs an absolute HOME"))
}

pub fn export_dir_in(home: &Path, project: &str, id: &str) -> io::Result<PathBuf> {
    if !is_safe_path_segment(project) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe clone project name: {project:?}"),
        ));
    }
    if !is_valid_clone_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid clone id: {id:?}"),
        ));
    }
    Ok(home.join(EXPORT_ROOT_DIR).join(project).join(id))
}

pub fn export_dir(project: &str, id: &str) -> io::Result<PathBuf> {
    export_dir_in(&host_home()?, project, id)
}

/// Ensure `<home>/.pithos-clones/<project>/<id>` exists as real (non-symlink)
/// directories with `0700` permissions on newly created entries.
pub fn prepare_export_dir_in(home: &Path, project: &str, id: &str) -> io::Result<PathBuf> {
    let target = export_dir_in(home, project, id)?;
    let root = home.join(EXPORT_ROOT_DIR);
    let proj_dir = root.join(project);
    for dir in [&root, &proj_dir, &target] {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let meta = fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            return Err(io::Error::other(format!(
                "{} must be a real directory, not a symlink or file",
                dir.display()
            )));
        }
    }
    Ok(target)
}

pub fn prepare_export_dir(project: &str, id: &str) -> io::Result<PathBuf> {
    prepare_export_dir_in(&host_home()?, project, id)
}

/// Atomically write `lease.json` (mode `0600`) inside the clone's export dir.
pub fn write_lease(export_dir: &Path, lease: &CloneLease) -> io::Result<()> {
    let dest = export_dir.join(LEASE_FILE);
    if fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::other(format!(
            "refusing symlinked lease file {}",
            dest.display()
        )));
    }
    let bytes = serde_json::to_vec(lease).map_err(io::Error::other)?;
    let tmp = export_dir.join(format!(".lease.{}.tmp", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    if let Err(e) = written.and_then(|()| fs::rename(&tmp, &dest)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Read `lease.json` from `export_dir`, returning `Ok(None)` if absent.
pub fn read_lease(export_dir: &Path) -> io::Result<Option<CloneLease>> {
    let path = export_dir.join(LEASE_FILE);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::other(format!(
            "lease path {} is not a regular file",
            path.display()
        )));
    }
    let text = fs::read_to_string(&path)?;
    let lease: CloneLease = serde_json::from_str(&text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid lease: {e}")))?;
    Ok(Some(lease))
}

/// Remove `lease.json` and delete `export_dir` if now empty.
pub fn remove_lease_and_empty_dir(export_dir: &Path) {
    let _ = fs::remove_file(export_dir.join(LEASE_FILE));
    let _ = fs::remove_dir(export_dir);
}

/// True when the host process `pid` still exists.
#[cfg(unix)]
pub fn pid_is_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` checks process existence without sending a signal.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == 0 {
        return true;
    }
    matches!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM))
}

#[cfg(not(unix))]
pub fn pid_is_alive(_pid: u32) -> bool {
    false
}

/// True when `lease.json` exists in `export_dir` and its recorded PID is alive.
pub fn is_lease_active(export_dir: &Path) -> bool {
    match read_lease(export_dir) {
        Ok(Some(lease)) => pid_is_alive(lease.pid),
        // Unreadable/corrupt lease errs on the safe side? Wait: a missing lease
        // is not active; a corrupt lease is handled during export validation.
        _ => false,
    }
}

/// Return true when Pithos should prepend `--name clone-<id>` on a `--clone`
/// Pi launch. Skips auto-naming when the user explicitly supplied a name,
/// session-selection, or info flag before `--`.
pub fn should_auto_name(pi_args: &[String]) -> bool {
    for arg in pi_args {
        if arg == "--" {
            break;
        }
        let s = arg.as_str();
        if matches!(
            s,
            "--name"
                | "-n"
                | "--continue"
                | "-c"
                | "--resume"
                | "-r"
                | "--session"
                | "--session-id"
                | "--fork"
                | "--no-session"
                | "--help"
                | "-h"
                | "--version"
                | "-v"
        ) || s.starts_with("--name=")
            || s.starts_with("--session=")
            || s.starts_with("--session-id=")
            || s.starts_with("--fork=")
        {
            return false;
        }
    }
    true
}

/// Startup warning lines printed once the clone has been created at `base_sha`.
pub fn startup_warning(base_sha: &str, branch: &str) -> Vec<String> {
    let short: String = base_sha.chars().take(12).collect();
    vec![
        format!(
            "uncommitted changes in your checkout are NOT in the clone (it starts from HEAD {short} on branch {branch})"
        ),
        "gitignored and untracked files (.env, node_modules, .pi/extensions, .pithos) are not copied into the clone".into(),
    ]
}

fn shell_quote_str(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn shell_quote(path: &Path) -> String {
    shell_quote_str(&path.to_string_lossy())
}

/// Render user-facing export summary and exact shell-quoted git commands.
/// Always targets host-derived flat branch names (`pithos-clone-<id>` and
/// optional `pithos-clone-<id>-extra-N` refs), never untrusted branch names
/// from inside the clone.
pub fn format_export_instructions(export: &CloneExport) -> Vec<String> {
    let host_branch = branch_name(&export.id);
    let q_branch = shell_quote_str(&host_branch);
    let q_refspec = shell_quote_str(&format!("{host_branch}:{host_branch}"));
    let q_range = shell_quote_str(&format!("HEAD..{host_branch}"));
    let extra_prefix = format!("{host_branch}-extra-");
    let extra_refs: Vec<&str> = export
        .exported_refs
        .iter()
        .map(String::as_str)
        .filter(|r| {
            r.strip_prefix(&extra_prefix)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();

    match (&export.bundle_path, &export.patch_path) {
        (Some(bundle), Some(patch)) => {
            let b = shell_quote(bundle);
            let p = shell_quote(patch);
            let mut lines = vec![
                format!(
                    "exported {} commit(s) to {} and uncommitted changes to {}:",
                    export.commit_count,
                    bundle.display(),
                    patch.display()
                ),
                format!("  git bundle list-heads {b}"),
            ];
            if export.has_head_commits {
                lines.push(format!("  git fetch {b} {q_refspec}"));
                lines.push(format!("  git log --stat {q_range}"));
                lines.push(format!("  git switch {q_branch}"));
                lines.push(format!("  git apply --stat {p}"));
                lines.push(format!("  git apply {p}"));
            } else {
                for extra in &extra_refs {
                    let q_extra = shell_quote_str(&format!("{extra}:{extra}"));
                    lines.push(format!("  git fetch {b} {q_extra}"));
                }
                let short_base: String = export.base_sha.chars().take(12).collect();
                lines.push(format!(
                    "  # uncommitted.patch applies on HEAD {short_base}:"
                ));
                lines.push(format!("  git apply --stat {p}"));
                lines.push(format!("  git apply {p}"));
            }
            if export.has_head_commits {
                for extra in &extra_refs {
                    let q_extra = shell_quote_str(&format!("{extra}:{extra}"));
                    lines.push(format!("  # extra branch: git fetch {b} {q_extra}"));
                }
            }
            lines
        }
        (Some(bundle), None) => {
            let b = shell_quote(bundle);
            let mut lines = vec![
                format!(
                    "exported {} commit(s) to {}:",
                    export.commit_count,
                    bundle.display()
                ),
                format!("  git bundle list-heads {b}"),
            ];
            if export.has_head_commits {
                lines.push(format!("  git fetch {b} {q_refspec}"));
                lines.push(format!("  git log --stat {q_range}"));
            }
            for extra in &extra_refs {
                let q_extra = shell_quote_str(&format!("{extra}:{extra}"));
                lines.push(format!("  git fetch {b} {q_extra}"));
            }
            lines
        }
        (None, Some(patch)) => {
            let p = shell_quote(patch);
            let short_base: String = export.base_sha.chars().take(12).collect();
            vec![
                format!(
                    "exported uncommitted changes to {} (applies on HEAD {}):",
                    patch.display(),
                    short_base
                ),
                format!("  git apply --stat {p}"),
                format!("  git apply {p}"),
            ]
        }
        (None, None) => vec![format!(
            "no new commits or uncommitted changes in clone {}; nothing exported",
            export.id
        )],
    }
}

/// Validate `cwd` as a local Git checkout (primary or trusted linked worktree).
pub fn resolve_local_source(cwd: &Path) -> Result<LocalCheckout, CloneError> {
    let checkout = cwd.canonicalize()?;
    workspace::target(&checkout)?;
    let dot_git = checkout.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => Ok(LocalCheckout {
            checkout,
            shared_git: None,
        }),
        Ok(meta) if meta.is_file() => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let shared = crate::worktree_trust::shared_git_for(&checkout)?;
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let shared: Option<PathBuf> = None;

            let Some(common) = shared else {
                return Err(CloneError::InvalidSource(
                    "this is an untrusted linked worktree; run `pithos worktree trust` from the primary checkout before using --clone".into(),
                ));
            };
            workspace::target(&common)?;
            if workspace::covers(&checkout, &common)? || workspace::covers(&common, &checkout)? {
                return Err(CloneError::InvalidSource(
                    "shared Git directory must not overlap the workspace".into(),
                ));
            }
            Ok(LocalCheckout {
                checkout,
                shared_git: Some(common),
            })
        }
        _ => Err(CloneError::InvalidSource(
            "--clone requires a Git repository (.git not found)".into(),
        )),
    }
}

/// Arguments for `docker volume create` for a labeled per-run clone volume.
pub fn create_volume_args(
    volume: &str,
    project: &str,
    id: &str,
    workspace_path: &str,
    image: &str,
) -> Vec<OsString> {
    vec![
        "volume".into(),
        "create".into(),
        "--label".into(),
        format!("{CLONE_LABEL}=true").into(),
        "--label".into(),
        format!("{PROJECT_LABEL}={project}").into(),
        "--label".into(),
        format!("{ID_LABEL}={id}").into(),
        "--label".into(),
        format!("{WORKSPACE_LABEL}={workspace_path}").into(),
        "--label".into(),
        format!("{IMAGE_LABEL}={image}").into(),
        volume.into(),
    ]
}

/// Arguments for the short-lived `--network none` clone init helper container.
pub fn init_container_args(
    image: &str,
    source: &CloneSource<'_>,
    volume: &str,
    workspace_path: &str,
    branch: &str,
) -> Result<Vec<OsString>, CloneError> {
    let mut args: Vec<OsString> = vec![
        "run".into(),
        "--rm".into(),
        "--pull=never".into(),
        "--network".into(),
        "none".into(),
        "--cap-drop=ALL".into(),
        "--cap-add=CHOWN".into(),
        "--cap-add=SETUID".into(),
        "--cap-add=SETGID".into(),
        "--security-opt=no-new-privileges".into(),
        "--user".into(),
        "0:0".into(),
    ];
    match source {
        CloneSource::Local {
            checkout,
            shared_git,
        } => {
            let src = checkout
                .to_str()
                .ok_or_else(|| CloneError::InvalidSource("workspace path must be UTF-8".into()))?;
            args.extend([
                "--mount".into(),
                workspace::mount_readonly(src, SOURCE_TARGET),
            ]);
            if let Some(common) = shared_git {
                let common_str = common.to_str().ok_or_else(|| {
                    CloneError::InvalidSource("shared Git path must be UTF-8".into())
                })?;
                args.extend([
                    "--mount".into(),
                    workspace::mount_readonly(common_str, common_str),
                ]);
            }
        }
    }
    args.extend([
        "--mount".into(),
        workspace::volume_mount(volume, workspace_path, false),
        "--entrypoint".into(),
        PYTHON.into(),
        image.into(),
        "-I".into(),
        "-c".into(),
        INIT_SCRIPT.into(),
        workspace_path.into(),
        branch.into(),
    ]);
    Ok(args)
}

/// Arguments for the short-lived `--network none` export helper container.
/// Passes host-trusted `base_sha` and `target_branch` explicitly so the export
/// helper never reads metadata from inside the clone volume.
pub fn export_container_args(
    image: &str,
    volume: &str,
    workspace_path: &str,
    export_dir_host: &Path,
    base_sha: &str,
    target_branch: &str,
) -> Result<Vec<OsString>, CloneError> {
    if !is_valid_sha(base_sha) {
        return Err(CloneError::Failed(format!(
            "invalid host base SHA: {base_sha:?}"
        )));
    }
    let export_src = export_dir_host
        .to_str()
        .ok_or_else(|| CloneError::Failed("export directory path must be UTF-8".into()))?;
    Ok(vec![
        "run".into(),
        "--rm".into(),
        "--pull=never".into(),
        "--network".into(),
        "none".into(),
        "--cap-drop=ALL".into(),
        "--security-opt=no-new-privileges".into(),
        "--user".into(),
        "501:20".into(),
        "--tmpfs".into(),
        "/tmp:rw,noexec,nosuid,size=128m".into(),
        "--mount".into(),
        workspace::volume_mount(volume, workspace_path, true),
        "--mount".into(),
        workspace::mount_target(export_src, EXPORT_TARGET),
        "--entrypoint".into(),
        PYTHON.into(),
        image.into(),
        "-I".into(),
        "-c".into(),
        EXPORT_SCRIPT.into(),
        workspace_path.into(),
        EXPORT_TARGET.into(),
        base_sha.into(),
        target_branch.into(),
    ])
}

#[derive(Deserialize)]
struct InitReply {
    base_sha: String,
}

#[derive(Deserialize)]
struct ExportReply {
    has_head_commits: bool,
    #[serde(default)]
    exported_refs: Vec<String>,
    commit_count: usize,
    has_bundle: bool,
    has_patch: bool,
}

/// Verify the clone volume still exists right before launching Pi so Docker
/// cannot silently auto-create an empty volume if something removed it.
pub fn verify_volume_exists(volume: &str) -> Result<(), CloneError> {
    let out = Command::new("docker")
        .args(["volume", "inspect", volume])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(CloneError::Failed(format!(
            "clone volume {volume} is missing before launch: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Create the host lease, create the per-run clone volume, and populate it from
/// `source`. Cleans up both the volume and lease if initialization fails.
pub fn create_and_init_clone(
    image: &str,
    project: &str,
    id: &str,
    source: &CloneSource<'_>,
    workspace_path: &str,
) -> Result<(String, String, String, PathBuf), CloneError> {
    let volume = volume_name(project, id);
    let branch = branch_name(id);
    let lease_dir = prepare_export_dir(project, id)?;
    let mut lease = CloneLease {
        pid: std::process::id(),
        volume: volume.clone(),
        project: project.to_owned(),
        id: id.to_owned(),
        workspace: workspace_path.to_owned(),
        base_sha: None,
    };
    write_lease(&lease_dir, &lease)?;

    let create_out = match Command::new("docker")
        .args(create_volume_args(
            &volume,
            project,
            id,
            workspace_path,
            image,
        ))
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            remove_lease_and_empty_dir(&lease_dir);
            return Err(CloneError::Io(e));
        }
    };
    if !create_out.status.success() {
        remove_lease_and_empty_dir(&lease_dir);
        return Err(CloneError::Failed(format!(
            "docker volume create {volume} failed: {}",
            String::from_utf8_lossy(&create_out.stderr).trim()
        )));
    }

    let init_args = match init_container_args(image, source, &volume, workspace_path, &branch) {
        Ok(args) => args,
        Err(e) => {
            let _ = remove_volume(&volume);
            remove_lease_and_empty_dir(&lease_dir);
            return Err(e);
        }
    };
    let init_out = match Command::new("docker")
        .args(&init_args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            let _ = remove_volume(&volume);
            remove_lease_and_empty_dir(&lease_dir);
            return Err(CloneError::Io(e));
        }
    };
    if !init_out.status.success() {
        let _ = remove_volume(&volume);
        remove_lease_and_empty_dir(&lease_dir);
        return Err(CloneError::Failed(format!(
            "clone init failed: {}",
            String::from_utf8_lossy(&init_out.stderr).trim()
        )));
    }
    let reply: InitReply = serde_json::from_slice(&init_out.stdout).map_err(|e| {
        let _ = remove_volume(&volume);
        remove_lease_and_empty_dir(&lease_dir);
        CloneError::Failed(format!("invalid clone init output: {e}"))
    })?;
    if !is_valid_sha(&reply.base_sha) {
        let _ = remove_volume(&volume);
        remove_lease_and_empty_dir(&lease_dir);
        return Err(CloneError::Failed(format!(
            "invalid HEAD SHA from clone init: {:?}",
            reply.base_sha
        )));
    }
    lease.base_sha = Some(reply.base_sha.clone());
    if let Err(e) = write_lease(&lease_dir, &lease) {
        let _ = remove_volume(&volume);
        remove_lease_and_empty_dir(&lease_dir);
        return Err(CloneError::Io(e));
    }
    Ok((volume, branch, reply.base_sha, lease_dir))
}

/// Export commits and uncommitted changes from `volume` into
/// `~/.pithos-clones/<project>/<id>/` using host-trusted `base_sha` and
/// host-derived branch `pithos-clone-<id>`.
pub fn export_clone_volume(
    image: &str,
    volume: &str,
    project: &str,
    id: &str,
    workspace_path: &str,
    base_sha: &str,
) -> Result<CloneExport, CloneError> {
    if !is_valid_sha(base_sha) {
        return Err(CloneError::Failed(format!(
            "cannot export {volume}: invalid base SHA {base_sha:?}"
        )));
    }
    let dest = prepare_export_dir(project, id)?;
    let target_branch = branch_name(id);
    let args = export_container_args(
        image,
        volume,
        workspace_path,
        &dest,
        base_sha,
        &target_branch,
    )?;
    let output = Command::new("docker")
        .args(&args)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(CloneError::Failed(format!(
            "clone export failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let reply: ExportReply = serde_json::from_slice(&output.stdout)
        .map_err(|e| CloneError::Failed(format!("invalid clone export output: {e}")))?;
    let bundle_path = reply.has_bundle.then(|| dest.join("commits.bundle"));
    let patch_path = reply.has_patch.then(|| dest.join("uncommitted.patch"));
    Ok(CloneExport {
        id: id.to_owned(),
        base_sha: base_sha.to_owned(),
        branch: target_branch,
        has_head_commits: reply.has_head_commits,
        exported_refs: reply.exported_refs,
        commit_count: reply.commit_count,
        bundle_path,
        patch_path,
    })
}

/// Remove a Docker volume by name.
pub fn remove_volume(volume: &str) -> io::Result<()> {
    let out = Command::new("docker")
        .args(["volume", "rm", volume])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "docker volume rm {volume} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
struct InspectVolume {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

/// Parse `docker volume inspect` JSON output into validated [`CloneVolume`]s.
/// Rejects malformed/unsafe `id`, `project`, or `workspace` labels.
pub fn parse_clone_volumes_json(stdout: &str) -> Result<Vec<CloneVolume>, io::Error> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let raw: Vec<InspectVolume> = serde_json::from_str(trimmed).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid volume JSON: {e}"),
        )
    })?;
    let mut out = Vec::new();
    for entry in raw {
        let Some(labels) = entry.labels else {
            continue;
        };
        if labels.get(CLONE_LABEL).map(String::as_str) != Some("true") {
            continue;
        }
        let Some(project) = labels.get(PROJECT_LABEL) else {
            continue;
        };
        let Some(id) = labels.get(ID_LABEL) else {
            continue;
        };
        let Some(workspace_path) = labels.get(WORKSPACE_LABEL) else {
            continue;
        };
        if !is_safe_path_segment(project)
            || !is_valid_clone_id(id)
            || workspace::target(Path::new(workspace_path)).is_err()
        {
            continue;
        }
        let image = labels.get(IMAGE_LABEL).cloned().unwrap_or_default();
        out.push(CloneVolume {
            name: entry.name,
            project: project.clone(),
            id: id.clone(),
            workspace: workspace_path.clone(),
            image,
        });
    }
    Ok(out)
}

fn is_missing_volume_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no such volume") || lower.contains("not found")
}

/// List all Docker volumes labeled `dev.pithos.clone=true` via `volume ls` +
/// per-volume `volume inspect` JSON (preserving commas, tabs, and spaces in
/// paths, and skipping volumes removed concurrently by exiting runs).
pub fn list_clone_volumes() -> io::Result<Vec<CloneVolume>> {
    let ls = Command::new("docker")
        .args([
            "volume",
            "ls",
            "--filter",
            &format!("label={CLONE_LABEL}=true"),
            "--format",
            "{{.Name}}",
        ])
        .stdin(Stdio::null())
        .output()?;
    if !ls.status.success() {
        return Err(io::Error::other(format!(
            "docker volume ls failed: {}",
            String::from_utf8_lossy(&ls.stderr).trim()
        )));
    }
    let names: Vec<String> = String::from_utf8_lossy(&ls.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let mut volumes = Vec::new();
    for name in names {
        let inspect = Command::new("docker")
            .args(["volume", "inspect", &name])
            .stdin(Stdio::null())
            .output()?;
        if !inspect.status.success() {
            let stderr = String::from_utf8_lossy(&inspect.stderr);
            if is_missing_volume_stderr(&stderr) {
                continue;
            }
            return Err(io::Error::other(format!(
                "docker volume inspect {name} failed: {}",
                stderr.trim()
            )));
        }
        volumes.extend(parse_clone_volumes_json(&String::from_utf8_lossy(
            &inspect.stdout,
        ))?);
    }
    Ok(volumes)
}

/// True when any container (running or stopped) currently references `volume`.
pub fn is_volume_in_use(volume: &str) -> io::Result<bool> {
    let out = Command::new("docker")
        .args(["ps", "-a", "-q", "--filter", &format!("volume={volume}")])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "docker ps --filter volume={volume} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Filter clone volumes to only those not referenced by any container AND not
/// owned by a live Pithos PID lease.
pub fn filter_unused_volumes<F, L>(
    volumes: Vec<CloneVolume>,
    mut in_use: F,
    mut lease_active: L,
) -> io::Result<Vec<CloneVolume>>
where
    F: FnMut(&str) -> io::Result<bool>,
    L: FnMut(&CloneVolume) -> bool,
{
    let mut unused = Vec::new();
    for vol in volumes {
        if lease_active(&vol) {
            continue;
        }
        if !in_use(&vol.name)? {
            unused.push(vol);
        }
    }
    Ok(unused)
}

/// Pick a local image that can run `clone_export.py` (`python3` + `git`) for a
/// leftover clone volume: prefers its recorded image, then `pithos:<project>`,
/// then `ghcr.io/anton-kochev/pithos:base`.
pub fn pick_export_image(vol: &CloneVolume) -> Option<String> {
    let mut candidates = Vec::new();
    if !vol.image.is_empty() {
        candidates.push(vol.image.clone());
    }
    candidates.push(format!("pithos:{}", vol.project));
    candidates.push(super::BASE_IMAGE_REF.to_owned());
    candidates
        .into_iter()
        .find(|candidate| super::inspect_local_image_id(candidate).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn commit_ids_may_be_sha1_or_sha256() {
        assert!(is_valid_sha(SHA));
        assert!(is_valid_sha(&"a".repeat(64)));
        assert!(!is_valid_sha(&"a".repeat(41)));
        assert!(!is_valid_sha(&"a".repeat(63)));
        assert!(!is_valid_sha(&"A".repeat(40)));
        assert!(!is_valid_sha(""));
    }

    #[test]
    fn naming_helpers_produce_unique_per_clone_identifiers() {
        assert_eq!(
            volume_name("demo", "a7f3c91b"),
            "pithos-clone-demo-a7f3c91b"
        );
        assert_eq!(branch_name("a7f3c91b"), "pithos-clone-a7f3c91b");
        assert!(
            !branch_name("a7f3c91b").contains('/'),
            "clone branch name must be flat (no '/') to avoid host D/F ref conflicts"
        );
        assert_eq!(
            container_name("demo", "a7f3c91b"),
            "pithos-demo-clone-a7f3c91b"
        );
        assert_eq!(
            holder_name("demo", "a7f3c91b"),
            "pithos-demo-clone-a7f3c91b-net"
        );
        assert_eq!(session_name("a7f3c91b"), "clone-a7f3c91b");
        assert_eq!(
            export_dir_in(Path::new("/Users/anton"), "demo", "a7f3c91b").unwrap(),
            PathBuf::from("/Users/anton/.pithos-clones/demo/a7f3c91b")
        );
        assert!(export_dir_in(Path::new("/Users/anton"), "../escape", "a7f3c91b").is_err());
        assert!(export_dir_in(Path::new("/Users/anton"), "demo", "not-hex!").is_err());
    }

    #[test]
    fn generate_clone_id_returns_eight_lowercase_hex_chars() {
        let a = generate_clone_id().unwrap();
        let b = generate_clone_id().unwrap();
        assert!(is_valid_clone_id(&a));
        assert!(is_valid_clone_id(&b));
        assert_ne!(a, b);
    }

    #[test]
    fn auto_naming_respects_explicit_session_name_and_info_flags() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert!(should_auto_name(&s(&[])));
        assert!(should_auto_name(&s(&["--model", "gpt-5", "Fix bug"])));
        assert!(should_auto_name(&s(&["--", "--name", "literal prompt"])));
        for blocked in [
            &["--name", "custom"][..],
            &["-n", "custom"][..],
            &["--name=custom"][..],
            &["--continue"][..],
            &["-c"][..],
            &["--resume"][..],
            &["-r"][..],
            &["--session", "abc"][..],
            &["--session=abc"][..],
            &["--session-id", "abc"][..],
            &["--session-id=abc"][..],
            &["--fork", "abc"][..],
            &["--fork=abc"][..],
            &["--no-session"][..],
            &["--help"][..],
            &["-h"][..],
            &["--version"][..],
            &["-v"][..],
        ] {
            assert!(
                !should_auto_name(&s(blocked)),
                "expected auto-naming disabled for {blocked:?}"
            );
        }
    }

    #[test]
    fn startup_warning_leads_with_uncommitted_changes_and_head_sha() {
        let lines = startup_warning(SHA, "pithos-clone-a7f3c91b");
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with(
            "uncommitted changes in your checkout are NOT in the clone (it starts from HEAD 0123456789ab"
        ));
        assert!(lines[1].contains(".env"));
        assert!(lines[1].contains(".pithos"));
    }

    #[test]
    fn format_export_instructions_handles_bundle_and_patch_together() {
        let export = CloneExport {
            id: "a7f3c91b".into(),
            base_sha: SHA.into(),
            branch: "pithos-clone-a7f3c91b".into(),
            has_head_commits: true,
            exported_refs: vec!["pithos-clone-a7f3c91b".into()],
            commit_count: 2,
            bundle_path: Some(PathBuf::from(
                "/Users/anton/.pithos-clones/demo/a7f3c91b/commits.bundle",
            )),
            patch_path: Some(PathBuf::from(
                "/Users/anton/.pithos-clones/demo/a7f3c91b/uncommitted.patch",
            )),
        };
        let joined = format_export_instructions(&export).join("\n");
        let fetch = joined
            .find("git fetch /Users/anton/.pithos-clones/demo/a7f3c91b/commits.bundle pithos-clone-a7f3c91b:pithos-clone-a7f3c91b")
            .expect("fetch command");
        let switch = joined
            .find("git switch pithos-clone-a7f3c91b")
            .expect("switch command");
        let apply_stat = joined.find("git apply --stat ").expect("apply --stat");
        let apply = joined.find("git apply /").expect("apply");
        assert!(fetch < switch && switch < apply_stat && apply_stat < apply);
    }

    #[test]
    fn format_export_instructions_ignores_untrusted_branch_and_quotes_metacharacters() {
        let export = CloneExport {
            id: "a7f3c91b".into(),
            base_sha: SHA.into(),
            // Even if a caller populates `branch` with shell metacharacters or
            // `main`, instructions always derive the target from `export.id`.
            branch: "main; $(touch /tmp/pwned)".into(),
            has_head_commits: true,
            exported_refs: vec![
                "pithos-clone-a7f3c91b".into(),
                "pithos-clone-a7f3c91b-extra-1".into(),
                "pithos-clone-a7f3c91b-extra-evil".into(),
                "evil;rm -rf ~".into(),
            ],
            commit_count: 1,
            bundle_path: Some(PathBuf::from("/tmp/dir with 'quote'/commits.bundle")),
            patch_path: None,
        };
        let joined = format_export_instructions(&export).join("\n");
        assert!(
            !joined.contains("pwned"),
            "untrusted branch leaked: {joined}"
        );
        assert!(!joined.contains("evil"), "unsanitized ref leaked: {joined}");
        assert!(is_missing_volume_stderr(
            "Error response from daemon: get x: no such volume"
        ));
        assert!(!is_missing_volume_stderr("permission denied"));
        assert!(
            !joined.contains("main:main"),
            "host main targeted: {joined}"
        );
        assert!(joined.contains("'/tmp/dir with '\\''quote'\\''/commits.bundle'"));
        assert!(joined.contains("pithos-clone-a7f3c91b:pithos-clone-a7f3c91b"));
        assert!(joined.contains("pithos-clone-a7f3c91b-extra-1:pithos-clone-a7f3c91b-extra-1"));
    }

    #[test]
    fn format_export_instructions_handles_patch_only_with_base_sha() {
        let export = CloneExport {
            id: "a7f3c91b".into(),
            base_sha: SHA.into(),
            branch: "pithos-clone-a7f3c91b".into(),
            has_head_commits: false,
            exported_refs: vec![],
            commit_count: 0,
            bundle_path: None,
            patch_path: Some(PathBuf::from("/tmp/uncommitted.patch")),
        };
        let joined = format_export_instructions(&export).join("\n");
        assert!(joined.contains("applies on HEAD 0123456789ab"));
        assert!(joined.contains("git apply --stat /tmp/uncommitted.patch"));
        assert!(joined.contains("git apply /tmp/uncommitted.patch"));
        assert!(!joined.contains("git fetch"));
    }

    #[test]
    fn format_export_instructions_handles_extra_branch_plus_patch_at_base() {
        let export = CloneExport {
            id: "a7f3c91b".into(),
            base_sha: SHA.into(),
            branch: "pithos-clone-a7f3c91b".into(),
            has_head_commits: false,
            exported_refs: vec!["pithos-clone-a7f3c91b-extra-1".into()],
            commit_count: 1,
            bundle_path: Some(PathBuf::from("/tmp/commits.bundle")),
            patch_path: Some(PathBuf::from("/tmp/uncommitted.patch")),
        };
        let joined = format_export_instructions(&export).join("\n");
        assert!(joined.contains("pithos-clone-a7f3c91b-extra-1:pithos-clone-a7f3c91b-extra-1"));
        assert!(joined.contains("applies on HEAD 0123456789ab"));
        assert!(!joined.contains("git switch pithos-clone-a7f3c91b"));
    }

    #[test]
    fn init_and_export_helper_args_pass_host_base_and_branch() {
        let source = CloneSource::Local {
            checkout: Path::new("/src/demo-wt"),
            shared_git: Some(Path::new("/src/demo/.git")),
        };
        let init = init_container_args(
            "pithos:demo",
            &source,
            "pithos-clone-demo-a7f3c91b",
            "/src/demo-wt",
            "pithos-clone-a7f3c91b",
        )
        .unwrap();
        let init_s: Vec<_> = init.iter().map(|s| s.to_string_lossy()).collect();
        assert!(init_s.windows(2).any(|w| w == ["--network", "none"]));
        assert!(init_s.iter().any(|s| s.contains("source=/src/demo-wt")
            && s.contains("target=/run/pithos-source")
            && s.contains("readonly")));
        assert!(init_s.iter().any(|s| s.contains("source=/src/demo/.git")
            && s.contains("target=/src/demo/.git")
            && s.contains("readonly")));

        let export = export_container_args(
            "pithos:demo",
            "pithos-clone-demo-a7f3c91b",
            "/src/demo-wt",
            Path::new("/Users/anton/.pithos-clones/demo/a7f3c91b"),
            SHA,
            "pithos-clone-a7f3c91b",
        )
        .unwrap();
        let export_s: Vec<_> = export.iter().map(|s| s.to_string_lossy()).collect();
        assert!(export_s.windows(2).any(|w| w == ["--network", "none"]));
        assert!(export_s.iter().any(|s| s == "--cap-drop=ALL"));
        assert!(
            export_s
                .iter()
                .any(|s| s == "--security-opt=no-new-privileges")
        );
        assert!(export_s.iter().any(|s| s.contains("type=volume")
            && s.contains("source=pithos-clone-demo-a7f3c91b")
            && s.contains("readonly")));
        assert_eq!(export_s[export_s.len() - 2], SHA);
        assert_eq!(export_s[export_s.len() - 1], "pithos-clone-a7f3c91b");

        assert!(
            export_container_args(
                "pithos:demo",
                "pithos-clone-demo-a7f3c91b",
                "/src/demo-wt",
                Path::new("/tmp/export"),
                "not-a-sha",
                "pithos-clone-a7f3c91b",
            )
            .is_err()
        );
    }

    #[test]
    fn parse_clone_volumes_json_validates_labels_and_handles_special_chars() {
        let json = serde_json::json!([
            {
                "Name": "pithos-clone-demo-11111111",
                "Labels": {
                    "dev.pithos.clone": "true",
                    "dev.pithos.project": "demo",
                    "dev.pithos.clone-id": "11111111",
                    "dev.pithos.clone-workspace": "/src/my, project\tname",
                    "dev.pithos.clone-image": "pithos:demo"
                }
            },
            {
                "Name": "pithos-clone-bad-id",
                "Labels": {
                    "dev.pithos.clone": "true",
                    "dev.pithos.project": "demo",
                    "dev.pithos.clone-id": "../escape",
                    "dev.pithos.clone-workspace": "/src/demo"
                }
            },
            {
                "Name": "pithos-clone-bad-ws",
                "Labels": {
                    "dev.pithos.clone": "true",
                    "dev.pithos.project": "demo",
                    "dev.pithos.clone-id": "22222222",
                    "dev.pithos.clone-workspace": "/home/pi/bad"
                }
            }
        ])
        .to_string();

        let parsed = parse_clone_volumes_json(&json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "11111111");
        assert_eq!(parsed[0].workspace, "/src/my, project\tname");
    }

    #[test]
    fn lease_round_trip_and_filter_skips_active_lease() {
        let temp = tempfile::tempdir().unwrap();
        let dir = prepare_export_dir_in(temp.path(), "demo", "a7f3c91b").unwrap();
        let lease = CloneLease {
            pid: std::process::id(),
            volume: volume_name("demo", "a7f3c91b"),
            project: "demo".into(),
            id: "a7f3c91b".into(),
            workspace: "/src/demo".into(),
            base_sha: Some(SHA.into()),
        };
        write_lease(&dir, &lease).unwrap();
        assert_eq!(read_lease(&dir).unwrap(), Some(lease));
        assert!(is_lease_active(&dir));

        let vols = vec![
            CloneVolume {
                name: volume_name("demo", "a7f3c91b"),
                project: "demo".into(),
                id: "a7f3c91b".into(),
                workspace: "/src/demo".into(),
                image: "pithos:demo".into(),
            },
            CloneVolume {
                name: volume_name("demo", "deadbeef"),
                project: "demo".into(),
                id: "deadbeef".into(),
                workspace: "/src/demo".into(),
                image: "pithos:demo".into(),
            },
        ];
        let unused = filter_unused_volumes(
            vols,
            |_| Ok(false),
            |vol| {
                export_dir_in(temp.path(), &vol.project, &vol.id).is_ok_and(|d| is_lease_active(&d))
            },
        )
        .unwrap();
        assert_eq!(unused.len(), 1);
        assert_eq!(unused[0].id, "deadbeef");

        remove_lease_and_empty_dir(&dir);
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_export_dir_refuses_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join(EXPORT_ROOT_DIR)).unwrap();
        assert!(prepare_export_dir_in(temp.path(), "demo", "a7f3c91b").is_err());
    }
}
