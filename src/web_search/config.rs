use super::provider::{SearchService, adapter};
use crate::docker::workspace::covers;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const WEB_DIR: &str = ".config/pithos/web";
const RUN_FILES: &str = ".pithos-run-files";
const CONTROL_DIRS: &[&str] = &[
    WEB_DIR,
    RUN_FILES,
    ".pithos-broker",
    ".pithos-browser-runs",
    // The dedicated host Chrome profile holds that browser's sign-ins.
    crate::browser::HOST_STATE_DIR,
    crate::docker::clone::EXPORT_ROOT_DIR,
    ".pithos-home-leases",
    ".docker",
    crate::worktree_trust::CONTROL_DIR,
    crate::github_broker::ENV_DIR,
    crate::llm_broker::ENV_DIR,
];
const PROVIDER: &str = "PITHOS_WEB_SEARCH_PROVIDER";
const MAX_CONFIG_BYTES: u64 = 16 * 1024;

/// These errors stop launch: skipping search would not hide a mounted file.
#[derive(Debug, thiserror::Error)]
pub enum WebConfigError {
    #[error("keep Pithos host control state outside every container bind mount")]
    HostStateMounted,
    #[error("cannot verify Pithos host control state")]
    HostStateUnavailable,
    #[error(
        "web search: keep the host .env and the installed pithos executable outside every container bind mount"
    )]
    Mounted,
    #[error(
        "web search: use a host-owned ~/.config/pithos/web directory (0700) and a regular .env file (0600, no links)"
    )]
    UnsafePath,
}

pub(crate) struct WebConfig(Setup);

enum Setup {
    Unconfigured,
    Unavailable,
    Configured {
        service: Box<SearchService>,
        socket_parent: PathBuf,
    },
}

impl WebConfig {
    pub(crate) fn load(
        mounts: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<Self, WebConfigError> {
        Setup::load(mounts).map(Self)
    }

    pub(crate) fn start(self, offline: bool) -> super::WebSession {
        use super::{WebSession, server::SearchBroker};
        if offline {
            return WebSession::Offline;
        }
        match self.0 {
            Setup::Unconfigured => WebSession::Unconfigured,
            Setup::Unavailable => WebSession::Unavailable,
            Setup::Configured {
                service,
                socket_parent,
            } => match SearchBroker::start(service, &socket_parent) {
                Ok(broker) => WebSession::Ready(broker),
                Err(_) => WebSession::Unavailable,
            },
        }
    }
}

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Guard caller-supplied binds even when Web isn't configured. A concurrent
/// run must not be able to replace the host-owned source for a later bind.
pub(crate) fn guard_mounts(
    mounts: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<(), WebConfigError> {
    let Some(home) = home() else { return Ok(()) };
    let rejected = |_| WebConfigError::HostStateUnavailable;
    let home = fs::canonicalize(home).map_err(rejected)?;
    for mount in mounts {
        let mount = fs::canonicalize(mount).map_err(rejected)?;
        for control in CONTROL_DIRS {
            let control = home.join(control);
            if paths_overlap(&mount, &control).map_err(rejected)? {
                return Err(WebConfigError::HostStateMounted);
            }
            if let Ok(resolved) = fs::canonicalize(&control) {
                if paths_overlap(&mount, &resolved).map_err(rejected)? {
                    return Err(WebConfigError::HostStateMounted);
                }
            }
        }
    }
    Ok(())
}

fn paths_overlap(mount: &Path, private: &Path) -> io::Result<bool> {
    if covers(mount, private)? || mount.starts_with(private) {
        return Ok(true);
    }
    match covers(private, mount) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result,
    }
}

fn trusted_private_dir(directory: &Path) -> bool {
    // SAFETY: geteuid takes no pointers and cannot fail.
    let uid = unsafe { libc::geteuid() };
    directory.ancestors().all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|meta| {
            let sticky_root = ancestor != directory && meta.uid() == 0 && meta.mode() & 0o1000 != 0;
            meta.is_dir()
                && [0, uid].contains(&meta.uid())
                && (meta.mode() & 0o022 == 0 || sticky_root)
                && (ancestor != directory || meta.uid() == uid && meta.mode() & 0o777 == 0o700)
        })
    })
}

pub(crate) fn new_run_dir(workspace: &Path) -> io::Result<tempfile::TempDir> {
    guard_mounts([workspace]).map_err(io::Error::other)?;
    let home = home().ok_or_else(|| io::Error::other("need an absolute host HOME"))?;
    let root = home.canonicalize()?.join(RUN_FILES);
    match fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !trusted_private_dir(&root) {
        return Err(io::Error::other(WebConfigError::HostStateUnavailable));
    }
    tempfile::Builder::new().prefix("run-").tempdir_in(root)
}

impl Setup {
    fn load(mounts: impl IntoIterator<Item = impl AsRef<Path>>) -> Result<Self, WebConfigError> {
        let Some(home) = home() else {
            return Ok(Self::Unconfigured);
        };
        match load_private_env(&home, WEB_DIR, mounts) {
            Ok(PrivateEnv::Missing) => Ok(Self::Unconfigured),
            Ok(PrivateEnv::Unusable) => Ok(Self::Unavailable),
            Ok(PrivateEnv::Fields { fields, directory }) => Ok(Self::parse(&fields, directory)),
            Err(PrivateEnvError::Mounted) => Err(WebConfigError::Mounted),
            Err(PrivateEnvError::UnsafePath) => Err(WebConfigError::UnsafePath),
        }
    }

    fn parse(fields: &BTreeMap<String, String>, socket_parent: PathBuf) -> Self {
        let Some(id) = fields.get(PROVIDER).filter(|id| !id.is_empty()) else {
            return Self::Unconfigured;
        };
        let Some(adapter) = adapter(id) else {
            return Self::Unavailable;
        };
        let Some(key) = fields.get(adapter.key_name()).filter(|key| !key.is_empty()) else {
            return Self::Unconfigured;
        };
        if !secret_value(key) {
            return Self::Unavailable;
        }
        Self::Configured {
            service: Box::new(SearchService::new(adapter, key.clone())),
            socket_parent,
        }
    }
}

/// A plausible secret: printable ASCII, no quotes, at most 1 KiB.
pub(crate) fn secret_value(value: &str) -> bool {
    value.len() <= 1024
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'\'' | b'"' | b'`'))
}

/// A host-owned `KEY=VALUE` file holding a secret Pi must never see.
pub(crate) enum PrivateEnv {
    Missing,
    /// Present and safely stored, but too big or not `KEY=VALUE` lines.
    Unusable,
    Fields {
        fields: BTreeMap<String, String>,
        /// The canonical private directory holding the file.
        directory: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivateEnvError {
    /// A container bind would expose the file or the pithos executable.
    Mounted,
    /// The directory or file is not private to this user.
    UnsafePath,
}

/// Ensure `~/<dir>` exists as a private `0700` directory owned by this user.
pub(crate) fn ensure_private_dir(home: &Path, dir: &str) -> io::Result<PathBuf> {
    let root = fs::canonicalize(home)?.join(dir);
    if let Some(parent) = root.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !trusted_private_dir(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "use a host-owned {} directory (0700, no symlinks)",
                root.display()
            ),
        ));
    }
    Ok(root)
}

/// A host-owned regular file holding secrets Pi must never see.
pub(crate) enum PrivateFile {
    Missing,
    TooLarge,
    Loaded {
        bytes: Vec<u8>,
        path: PathBuf,
        directory: PathBuf,
    },
}

/// Load `~/<dir>/<file_name>`: a 0700 directory owned by this user, a 0600
/// regular file with one link, outside every bind in `mounts`.
pub(crate) fn load_private_file(
    home: &Path,
    dir: &str,
    file_name: &str,
    max_bytes: u64,
    mounts: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<PrivateFile, PrivateEnvError> {
    let named_path = home.join(dir).join(file_name);
    match fs::symlink_metadata(&named_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(PrivateFile::Missing),
        Err(_) => return Err(PrivateEnvError::UnsafePath),
        Ok(_) => {}
    }
    let path = fs::canonicalize(home)
        .map_err(|_| PrivateEnvError::UnsafePath)?
        .join(dir)
        .join(file_name);
    let directory = path
        .parent()
        .expect("fixed config path has a parent")
        .to_owned();
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|_| PrivateEnvError::UnsafePath)?;
    let covers =
        |root: &Path, path: &Path| covers(root, path).map_err(|_| PrivateEnvError::UnsafePath);
    for source in mounts {
        let source = fs::canonicalize(source).map_err(|_| PrivateEnvError::UnsafePath)?;
        if covers(&source, &path)? || covers(&source, &exe)? || covers(&directory, &source)? {
            return Err(PrivateEnvError::Mounted);
        }
    }

    // The host owns the directory, including any per-run names inside it.
    if !trusted_private_dir(&directory) {
        return Err(PrivateEnvError::UnsafePath);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| PrivateEnvError::UnsafePath)?;
    let meta = file.metadata().map_err(|_| PrivateEnvError::UnsafePath)?;
    // SAFETY: geteuid takes no pointers and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o777 != 0o600 || meta.nlink() != 1 {
        return Err(PrivateEnvError::UnsafePath);
    }
    if meta.len() > max_bytes {
        return Ok(PrivateFile::TooLarge);
    }
    let mut bytes = Vec::new();
    if file.take(max_bytes + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > max_bytes {
        return Ok(PrivateFile::TooLarge);
    }
    Ok(PrivateFile::Loaded {
        bytes,
        path,
        directory,
    })
}

/// Load `~/<dir>/.env`: a 0700 directory owned by this user, a 0600 regular
/// file with one link, outside every bind in `mounts`.
pub(crate) fn load_private_env(
    home: &Path,
    dir: &str,
    mounts: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<PrivateEnv, PrivateEnvError> {
    let (bytes, directory) = match load_private_file(home, dir, ".env", MAX_CONFIG_BYTES, mounts)? {
        PrivateFile::Missing => return Ok(PrivateEnv::Missing),
        PrivateFile::TooLarge => return Ok(PrivateEnv::Unusable),
        PrivateFile::Loaded {
            bytes, directory, ..
        } => (bytes, directory),
    };
    let Some(fields) = std::str::from_utf8(&bytes).ok().and_then(parse_fields) else {
        return Ok(PrivateEnv::Unusable);
    };
    Ok(PrivateEnv::Fields { fields, directory })
}

/// `KEY=VALUE` lines; blank lines and `#` comments are skipped. `None` for
/// a malformed line or a repeated key.
fn parse_fields(text: &str) -> Option<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let (name, value) = line.split_once('=')?;
        let name = name.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            || fields
                .insert(name.to_owned(), value.trim().to_owned())
                .is_some()
        {
            return None;
        }
    }
    Some(fields)
}
