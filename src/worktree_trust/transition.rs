//! The one-time transition fence (ADR 0015). No production activation writer.

use fs2::FileExt;
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

// A direct child avoids making the optional dotfiles/.config layout a
// prerequisite of every ordinary launch.
pub const ACTIVE_CONTROL_DIR: &str = ".pithos-worktree-admission-v1";

/// A host account has one transition namespace, even when its launchers use
/// different process HOME values or Docker contexts.
pub fn account_home() -> io::Result<PathBuf> {
    resolve_account_home().map_err(login_home_error)
}

fn login_home_error(error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "Pithos requires a readable login home owned by the effective account and not writable by group or others; a HOME override does not replace it: {error}"
        ),
    )
}

fn resolve_account_home() -> io::Result<PathBuf> {
    use std::{ffi::OsStr, mem::MaybeUninit, os::unix::ffi::OsStrExt, ptr};
    let mut size = 4096;
    loop {
        let mut buffer = vec![0_u8; size];
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = ptr::null_mut();
        // SAFETY: getpwuid_r receives a valid writable passwd slot, buffer and
        // result pointer. The buffer outlives all reads of returned strings.
        let code = unsafe {
            libc::getpwuid_r(
                super::uid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if code == libc::ERANGE && size < 256 * 1024 {
            size *= 2;
            continue;
        }
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        if result != entry.as_mut_ptr() {
            return Err(super::refused("host account record unavailable"));
        }
        // SAFETY: success with result pointing to entry initializes the struct.
        let entry = unsafe { entry.assume_init() };
        let offset = (entry.pw_dir as usize)
            .checked_sub(buffer.as_ptr() as usize)
            .filter(|offset| *offset < buffer.len())
            .ok_or_else(|| super::refused("invalid host account home"))?;
        let bytes = &buffer[offset..];
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| super::refused("unterminated host account home"))?;
        let path = PathBuf::from(OsStr::from_bytes(&bytes[..end]));
        if entry.pw_uid != super::uid() || !path.is_absolute() {
            return Err(super::refused("need an absolute effective account home"));
        }
        return path.canonicalize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyState {
    Inactive,
    Active,
}

#[derive(Debug)]
#[must_use = "the transition gate must remain owned through the launch lifetime"]
pub struct TransitionGate {
    _home: PathBuf,
    _dir: File,
    state: PolicyState,
    strict_home: bool,
}

impl Drop for TransitionGate {
    fn drop(&mut self) {
        // A fork in another thread can briefly inherit this descriptor before
        // exec closes it. The host owner, not that child, ends this lease.
        let _ = FileExt::unlock(&self._dir);
    }
}

impl TransitionGate {
    pub fn state(&self) -> PolicyState {
        self.state
    }

    /// Protect the account-wide namespace even when it does not exist yet.
    /// Call with every planned host bind, not a repository-selected subset.
    pub fn protect_bind_sources<'a>(
        &self,
        sources: impl IntoIterator<Item = &'a Path>,
    ) -> io::Result<()> {
        verify_gate_home(&self._home, &self._dir, self.strict_home)?;
        let root = self._home.join(ACTIVE_CONTROL_DIR);
        for source in sources {
            super::disjoint(&root, &source.canonicalize()?)?;
        }
        Ok(())
    }

    /// The active registry is a different namespace from preparation-only
    /// permissions. Opening it never creates or activates state.
    pub(super) fn active_registry(&self) -> io::Result<(super::Store, PathBuf)> {
        if self.state != PolicyState::Active {
            return Err(super::refused("worktree admission is not active"));
        }
        verify_gate_home(&self._home, &self._dir, true)?;
        if policy_state(&self._home, &self._dir)? != PolicyState::Active {
            return Err(super::refused("worktree admission activation changed"));
        }
        let root = self._home.join(ACTIVE_CONTROL_DIR);
        let path = root.join("registry");
        let dir = super::trusted_directory(&path, true)?;
        Ok((super::Store { path, dir }, root))
    }

    /// All active home consumers use the same account-owned namespace, even
    /// when ordinary process HOME and the selected Docker engine differ.
    pub(crate) fn active_home_root(&self) -> io::Result<PathBuf> {
        let (_, root) = self.active_registry()?;
        Ok(root.join("home-leases"))
    }

    pub fn enter_launch() -> io::Result<Self> {
        Self::open_under(&account_home()?, false)
    }

    /// Until the active launch paths are qualified, a recognized active
    /// marker must never fall back to the ordinary launch policy.
    pub fn enter_inactive_launch() -> io::Result<Self> {
        Self::enter_launch()?.require_inactive()
    }

    pub(crate) fn verify_inactive(&self) -> io::Result<()> {
        verify_gate_home(&self._home, &self._dir, self.strict_home)?;
        if self.state != PolicyState::Inactive
            || policy_state(&self._home, &self._dir)? != PolicyState::Inactive
        {
            return Err(super::refused(
                "worktree admission is active; this launcher cannot consume it yet",
            ));
        }
        Ok(())
    }

    fn require_inactive(self) -> io::Result<Self> {
        if self.state == PolicyState::Active {
            return Err(super::refused(
                "worktree admission is active; this launcher cannot consume it yet",
            ));
        }
        Ok(self)
    }

    pub fn enter_transition() -> io::Result<Self> {
        Self::open_under(&account_home()?, true)
    }

    #[cfg(test)]
    pub(crate) fn inactive_fixture(home: &Path) -> io::Result<Self> {
        Self::open_under(home, false)?.require_inactive()
    }

    #[cfg(test)]
    pub(crate) fn transition_fixture(home: &Path) -> io::Result<Self> {
        Self::open_under(home, true)
    }

    #[cfg(test)]
    pub(crate) fn active_fixture(home: &Path) -> io::Result<Self> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let root = home.join(ACTIVE_CONTROL_DIR);
        fs::create_dir(&root)?;
        let registry = root.join("registry");
        fs::create_dir(&registry)?;
        for dir in [&root, &registry] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let marker = root.join("active");
        fs::write(&marker, b"pithos-worktree-admission-v1\n")?;
        fs::set_permissions(marker, fs::Permissions::from_mode(0o600))?;
        Self::open_under(home, false)
    }

    #[cfg(test)]
    pub(crate) fn reopen_active_fixture(home: &Path) -> io::Result<Self> {
        let gate = Self::open_under(home, false)?;
        if gate.state != PolicyState::Active {
            return Err(super::refused("fixture not active"));
        }
        Ok(gate)
    }

    pub(super) fn open_under(home: &Path, exclusive: bool) -> io::Result<Self> {
        let dir = open_gate_home(home)?;
        if exclusive {
            FileExt::try_lock_exclusive(&dir)?;
        } else {
            FileExt::try_lock_shared(&dir)?;
        }
        verify_gate_home(home, &dir, exclusive)?;
        let state = policy_state(home, &dir)?;
        let strict_home = exclusive || state == PolicyState::Active;
        verify_gate_home(home, &dir, strict_home)?;
        Ok(Self {
            _home: home.to_owned(),
            _dir: dir,
            state,
            strict_home,
        })
    }
}

// Inactive launches retain the ordinary home requirement rather than inheriting
// the opt-in registry's strict ancestor policy. Activation and active use both
// require the stronger stable-home check; no unsafe marker is treated as absent.
fn open_gate_home(home: &Path) -> io::Result<File> {
    let open = || {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(super::DIRECTORY)
            .open(home)?;
        super::check_directory(&dir, true, false)?;
        if home.canonicalize()? != home {
            return Err(super::refused("host account home changed"));
        }
        Ok(dir)
    };
    open().map_err(login_home_error)
}

fn verify_gate_home(home: &Path, pinned: &File, strict: bool) -> io::Result<()> {
    if strict {
        super::verify_directory(home, pinned, false)
    } else if super::same_file(pinned, &open_gate_home(home)?)? {
        Ok(())
    } else {
        Err(super::refused("host account home identity changed"))
    }
}

fn policy_state(home: &Path, home_dir: &File) -> io::Result<PolicyState> {
    let dir = match super::open_at(home_dir, ACTIVE_CONTROL_DIR, super::DIRECTORY, 0) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(PolicyState::Inactive),
        Err(error) => return Err(error),
    };
    super::check_directory(&dir, true, true)?;
    let marker = match super::read_record(&dir, "active", true) {
        Ok(marker) => marker,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(PolicyState::Inactive),
        Err(error) => return Err(error),
    };
    super::verify_directory(&home.join(ACTIVE_CONTROL_DIR), &dir, true)?;
    if marker == b"pithos-worktree-admission-v1\n" {
        Ok(PolicyState::Active)
    } else {
        Err(super::refused(
            "invalid worktree admission activation record",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn account_home_reads_os_record_not_environment() {
        // Process isolation avoids mutating HOME while other Rust tests run.
        if let Some(expected) = std::env::var_os("PITHOS_FIXTURE_ACCOUNT_HOME") {
            assert_eq!(account_home().unwrap(), PathBuf::from(expected));
            return;
        }
        let expected = account_home().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        assert_ne!(tmp.path().canonicalize().unwrap(), expected);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worktree_trust::transition::tests::account_home_reads_os_record_not_environment",
            ])
            .env("HOME", tmp.path())
            .env("PITHOS_FIXTURE_ACCOUNT_HOME", expected)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn only_a_valid_private_activation_record_is_active() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let root = home.join(ACTIVE_CONTROL_DIR);
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            TransitionGate::open_under(&home, false).unwrap().state(),
            PolicyState::Inactive
        );
        let marker = root.join("active");
        fs::write(&marker, b"pithos-worktree-admission-v1\n").unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            TransitionGate::open_under(&home, false).unwrap().state(),
            PolicyState::Active
        );
        assert!(
            TransitionGate::open_under(&home, false)
                .unwrap()
                .require_inactive()
                .is_err()
        );
        fs::write(&marker, b"unknown\n").unwrap();
        assert!(TransitionGate::open_under(&home, false).is_err());
        fs::write(&marker, b"pithos-worktree-admission-v1\n").unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(TransitionGate::open_under(&home, false).is_err());
    }

    #[test]
    fn unsuitable_login_home_has_an_actionable_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let alternate = root.join("alternate-home");
        let login = root.join("login-home");
        fs::create_dir(&alternate).unwrap();
        let error = TransitionGate::open_under(&login, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("HOME override does not replace it")
        );
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o775)).unwrap();
        let error = TransitionGate::open_under(&login, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not writable by group or others")
        );
        assert!(TransitionGate::open_under(&alternate, false).is_ok());
    }

    #[test]
    fn inactive_gate_accepts_symlinked_dotfiles_without_following_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let dotfiles = root.join("dotfiles");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&dotfiles).unwrap();
        std::os::unix::fs::symlink(&dotfiles, home.join(".config")).unwrap();
        assert_eq!(
            TransitionGate::open_under(&home, false).unwrap().state(),
            PolicyState::Inactive
        );
        assert!(fs::read_dir(&dotfiles).unwrap().next().is_none());
    }

    #[test]
    fn inactive_gate_does_not_impose_trust_ancestor_policy_on_ordinary_launches() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let parent = root.join("shared-parent");
        let home = parent.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o775)).unwrap();
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let gate = TransitionGate::open_under(&home, false).unwrap();
        assert_eq!(gate.state(), PolicyState::Inactive);
        gate.protect_bind_sources([workspace.as_path()]).unwrap();
        drop(gate);
        // The strict stable-ancestor rule still applies to activation and
        // recognised active state.
        assert!(TransitionGate::open_under(&home, true).is_err());
        let active = home.join(ACTIVE_CONTROL_DIR);
        fs::create_dir(&active).unwrap();
        fs::set_permissions(&active, fs::Permissions::from_mode(0o700)).unwrap();
        let marker = active.join("active");
        fs::write(&marker, b"pithos-worktree-admission-v1\n").unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(TransitionGate::open_under(&home, false).is_err());
    }

    #[test]
    fn gate_protects_its_account_namespace_before_state_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let workspace = root.join("workspace");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&workspace).unwrap();
        let gate = TransitionGate::open_under(&home, false).unwrap();
        gate.protect_bind_sources([workspace.as_path()]).unwrap();
        assert!(gate.protect_bind_sources([home.as_path()]).is_err());
        assert!(gate.protect_bind_sources([root.as_path()]).is_err());
        assert!(!home.join(ACTIVE_CONTROL_DIR).exists());
    }

    #[test]
    fn shared_gate_fences_transition_without_creating_state() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let first = TransitionGate::open_under(&home, false).unwrap();
        let second = TransitionGate::open_under(&home, false).unwrap();
        assert_eq!(first.state(), PolicyState::Inactive);
        assert_eq!(second.state(), PolicyState::Inactive);
        assert_eq!(
            TransitionGate::open_under(&home, true)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        assert!(TransitionGate::open_under(&home, true).is_err());
        drop(second);
        let transition = TransitionGate::open_under(&home, true).unwrap();
        assert!(TransitionGate::open_under(&home, false).is_err());
        drop(transition);
        assert!(TransitionGate::open_under(&home, false).is_ok());
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    }
}
