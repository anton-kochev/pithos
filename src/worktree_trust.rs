//! Opt-in shared Git access for linked worktrees (ADR 0004).
//!
//! `pithos worktree trust` records one primary checkout. A later Pi launch
//! from a registered linked worktree of that checkout bind-mounts the
//! primary's `.git` at its host path, so `/commit` writes straight to the
//! worktree's branch. Nothing here runs Git on the host. A checkout's `.git`
//! pointer is only a lead: it must match the registration it names and a
//! saved record, or no mount is added.
//!
//! Stable paths are a usage condition, not a guarantee. These checks see the
//! paths before launch; they cannot stop another process moving them later.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// Host-only record directory, relative to `HOME`. Never bind it into a container.
pub const CONTROL_DIR: &str = ".config/pithos/worktrees";
const CONTRACT: &str = "stable-path-v1";
const MAX_FILE: u64 = 4096;

fn refused(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| refused("worktree trust needs an absolute HOME"))
}

/// Saved permission for one primary checkout. The identities catch a
/// repository that was moved or replaced after trust was granted.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    contract: String,
    primary: String,
    root: [u64; 2],
    git: [u64; 2],
}

/// Device and inode of a real directory (not a symlink).
fn dir_id(path: &Path) -> io::Result<[u64; 2]> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(refused(format!("{} is not a directory", path.display())));
    }
    Ok([meta.dev(), meta.ino()])
}

/// Read a small regular file without following a symlink at its last component.
fn read_small(path: &Path) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err(refused(format!("{} is not a small file", path.display())));
    }
    let mut text = String::new();
    file.take(MAX_FILE).read_to_string(&mut text)?;
    Ok(text)
}

fn record_path(home: &Path, primary: &Path) -> io::Result<PathBuf> {
    let text = primary
        .to_str()
        .ok_or_else(|| refused("repository path must be UTF-8"))?;
    let key: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(home.join(CONTROL_DIR).join(format!("{key}.json")))
}

/// A primary checkout as seen right now: canonical path with a real `.git` directory.
#[derive(Debug)]
pub struct Primary {
    path: PathBuf,
    common: PathBuf,
}

impl Primary {
    /// `cwd` must be the primary checkout itself, not a linked worktree or subdirectory.
    pub fn at(cwd: &Path) -> io::Result<Self> {
        let path = cwd.canonicalize()?;
        let common = path.join(".git");
        match fs::symlink_metadata(&common) {
            Ok(meta) if meta.is_dir() => Ok(Self { path, common }),
            Ok(meta) if meta.is_file() => Err(refused(
                "this is a linked worktree; run `pithos worktree trust` from the primary checkout",
            )),
            _ => Err(refused(
                "run this from the top of a Git primary checkout (one with a .git directory)",
            )),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn common(&self) -> &Path {
        &self.common
    }

    fn record(&self) -> io::Result<Record> {
        Ok(Record {
            contract: CONTRACT.into(),
            primary: self
                .path
                .to_str()
                .ok_or_else(|| refused("repository path must be UTF-8"))?
                .into(),
            root: dir_id(&self.path)?,
            git: dir_id(&self.common)?,
        })
    }
}

/// Save permission for this primary checkout and all its registered worktrees.
pub fn trust(primary: &Primary) -> io::Result<()> {
    trust_in(&home()?, primary)
}

fn trust_in(home: &Path, primary: &Primary) -> io::Result<()> {
    let path = record_path(home, &primary.path)?;
    let dir = path.parent().expect("record has a parent");
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let bytes = serde_json::to_vec(&primary.record()?).map_err(io::Error::other)?;
    let tmp = dir.join(format!(".{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    if let Err(e) = written.and_then(|()| fs::rename(&tmp, &path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Remove saved permission. Returns whether there was one. Running
/// containers keep their mounts until removed.
pub fn untrust(primary: &Path) -> io::Result<bool> {
    untrust_in(&home()?, primary)
}

fn untrust_in(home: &Path, primary: &Path) -> io::Result<bool> {
    match fs::remove_file(record_path(home, &primary.canonicalize()?)?) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn load(home: &Path, primary: &Path) -> io::Result<Option<Record>> {
    let path = record_path(home, primary)?;
    let text = match read_small(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = fs::symlink_metadata(&path)?;
    if meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "unsafe worktree trust record {}; remove it and trust again",
            path.display()
        )));
    }
    // Records from older builds use another shape; they grant nothing.
    Ok(serde_json::from_str::<Record>(&text)
        .ok()
        .filter(|r| r.contract == CONTRACT))
}

/// The primary's `.git` directory to mount for a Pi launch in `checkout`, or
/// `None` when the checkout is not a trusted, registered linked worktree.
/// Errors only when trust exists but the repository no longer matches it.
pub fn shared_git_for(checkout: &Path) -> io::Result<Option<PathBuf>> {
    shared_git_in(&home()?, checkout)
}

fn shared_git_in(home: &Path, checkout: &Path) -> io::Result<Option<PathBuf>> {
    let pointer = checkout.join(".git");
    match fs::symlink_metadata(&pointer) {
        Ok(meta) if meta.is_file() => {}
        // A primary checkout already has its .git inside the workspace.
        _ => return Ok(None),
    }
    let text = read_small(&pointer)?;
    let Some(admin) = text
        .strip_prefix("gitdir: ")
        .and_then(|s| s.strip_suffix('\n'))
        .map(Path::new)
        .filter(|p| p.is_absolute())
    else {
        return Ok(None);
    };
    // The pointer must already be canonical, so no symlink can redirect it.
    if admin.canonicalize().ok().as_deref() != Some(admin) {
        return Ok(None);
    }
    let Some(worktrees) = admin.parent().filter(|p| p.ends_with("worktrees")) else {
        return Ok(None);
    };
    let Some(common) = worktrees.parent().filter(|p| p.ends_with(".git")) else {
        return Ok(None);
    };
    let primary = common.parent().expect(".git has a parent");
    // Git's own back-link: the registration must name this checkout.
    match read_small(&admin.join("gitdir")) {
        Ok(back) if back.strip_suffix('\n') == pointer.to_str() => {}
        _ => return Ok(None),
    }
    let Some(record) = load(home, primary)? else {
        return Ok(None);
    };
    if record.primary.as_str() != primary.to_str().unwrap_or_default()
        || dir_id(primary).ok() != Some(record.root)
        || dir_id(common).ok() != Some(record.git)
    {
        return Err(refused(format!(
            "{} changed since it was trusted; run `pithos worktree trust` there again, \
             or `pithos worktree untrust` to launch without shared Git",
            primary.display()
        )));
    }
    Ok(Some(common.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A temp root holding `home/`, a primary `repo/` and a linked `repo-a/`.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let home = base.join("home");
        let repo = base.join("repo");
        let linked = base.join("repo-a");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "seed",
            ],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "a",
                linked.to_str().unwrap(),
            ],
        );
        (root, home, repo, linked)
    }

    #[test]
    fn untrusted_linked_worktree_gets_no_mount() {
        let (_root, home, _repo, linked) = fixture();
        assert_eq!(shared_git_in(&home, &linked).unwrap(), None);
    }

    #[test]
    fn trusted_linked_worktree_gets_the_primary_git_directory() {
        let (_root, home, repo, linked) = fixture();
        trust_in(&home, &Primary::at(&repo).unwrap()).unwrap();
        assert_eq!(
            shared_git_in(&home, &linked).unwrap(),
            Some(repo.join(".git"))
        );
        assert_eq!(shared_git_in(&home, &repo).unwrap(), None);
        let mode = fs::metadata(record_path(&home, &repo).unwrap())
            .unwrap()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn untrust_removes_the_mount() {
        let (_root, home, repo, linked) = fixture();
        trust_in(&home, &Primary::at(&repo).unwrap()).unwrap();
        assert!(untrust_in(&home, &repo).unwrap());
        assert!(!untrust_in(&home, &repo).unwrap());
        assert_eq!(shared_git_in(&home, &linked).unwrap(), None);
    }

    #[test]
    fn trust_must_run_in_the_primary_checkout() {
        let (_root, _home, repo, linked) = fixture();
        assert!(Primary::at(&linked).is_err());
        assert!(Primary::at(&repo.join(".git")).is_err());
    }

    #[test]
    fn forged_pointer_without_registration_gets_no_mount() {
        let (_root, home, repo, _linked) = fixture();
        trust_in(&home, &Primary::at(&repo).unwrap()).unwrap();
        let fake = home.parent().unwrap().join("fake");
        fs::create_dir(&fake).unwrap();
        let admin = repo.join(".git/worktrees/repo-a");
        fs::write(fake.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert_eq!(shared_git_in(&home, &fake).unwrap(), None);
        fs::write(
            fake.join(".git"),
            format!("gitdir: {}\n", repo.join(".git").display()),
        )
        .unwrap();
        assert_eq!(shared_git_in(&home, &fake).unwrap(), None);
    }

    #[test]
    fn replaced_repository_is_refused_until_trusted_again() {
        let (_root, home, repo, linked) = fixture();
        trust_in(&home, &Primary::at(&repo).unwrap()).unwrap();
        let path = record_path(&home, &repo).unwrap();
        let mut record: Record = serde_json::from_str(&read_small(&path).unwrap()).unwrap();
        record.git[1] += 1;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(shared_git_in(&home, &linked).is_err());
        trust_in(&home, &Primary::at(&repo).unwrap()).unwrap();
        assert!(shared_git_in(&home, &linked).unwrap().is_some());
    }

    #[test]
    fn records_from_older_builds_grant_nothing() {
        let (_root, home, repo, linked) = fixture();
        let path = record_path(&home, &repo).unwrap();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        fs::write(&path, br#"{"version":2,"primary":"x"}"#).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert_eq!(shared_git_in(&home, &linked).unwrap(), None);
    }
}
