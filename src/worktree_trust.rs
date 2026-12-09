//! Host-only approval of writable shared Git access for registered linked worktrees.
//!
//! Approval is attached to a primary checkout's identity, never to a checkout's
//! gitfile. No repository-provided config, Git discovery or subprocess is used.
pub mod admission;
#[allow(dead_code)] // Active guard owner is wired separately.
pub(crate) mod guard_run;
pub mod mounts;
#[allow(dead_code)]
pub(crate) mod plain_run;
pub mod transition;

use crate::docker::workspace::{PiBinds, covers, target};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::{CStr, CString},
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd, IntoRawFd},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub const CONTROL_DIR: &str = ".config/pithos/worktrees";
const MAX_RECORD: usize = 4096;
const MAX_APPROVALS: usize = 32;
const MAX_REGISTRATIONS: usize = 256;
const VERSION: u8 = 2;
const ACTIVE_VERSION: u8 = 3;
const PERMISSION: &str = "pi-shared-git-rw";
const DIRECTORY: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_NEXT_PUBLICATION_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_NEXT_REPLACEMENT:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    static FAIL_NEXT_PARENT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_SYNC_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static FAIL_PUBLICATION_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn fail_next_publication_sync() {
    FAIL_NEXT_PUBLICATION_SYNC.with(|flag| flag.set(true));
}
#[cfg(test)]
pub(crate) fn fail_next_update_sync() {
    FAIL_NEXT_SYNC.with(|flag| flag.set(true));
}

#[cfg(test)]
pub(crate) fn fail_update_after(successes: usize) {
    FAIL_SYNC_AFTER.with(|remaining| remaining.set(Some(successes)));
}

#[cfg(test)]
pub(crate) fn fail_publication_after(successes: usize) {
    FAIL_PUBLICATION_AFTER.with(|remaining| remaining.set(Some(successes)));
}

#[cfg(test)]
pub(crate) fn fail_next_replacement() {
    FAIL_NEXT_REPLACEMENT.with(|flag| flag.set(true));
}

fn sync_directory_entry(parent: &File) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_NEXT_PARENT_SYNC.with(|fail| fail.replace(false)) {
        return Err(io::Error::other("fixture parent directory sync failed"));
    }
    parent.sync_all()
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| refused("need an absolute host HOME for worktree approval"))?
        .canonicalize()
}

/// The paths and identities for the host consent prompt. Keeping the directories
/// open prevents inode reuse while the operator is deciding.
pub struct PreparedGrant {
    home: PathBuf,
    home_dir: File,
    anchor: Anchor,
}

impl PreparedGrant {
    pub fn primary(&self) -> &Path {
        &self.anchor.primary
    }

    pub fn common(&self) -> &Path {
        &self.anchor.common
    }

    /// Revalidate the identity shown in the consent prompt before persisting it.
    pub fn grant(self) -> io::Result<()> {
        verify_directory(&self.home, &self.home_dir, false)?;
        self.anchor.verify()?;
        let proposed = self.home.join(CONTROL_DIR);
        disjoint(&proposed, self.primary())?;
        disjoint(&proposed, self.common())?;
        let store = Store::open_under(&self.home, self.home_dir.try_clone()?, true)?
            .ok_or_else(|| refused("approval store unavailable"))?;
        publish_grant(&store, &proposed, &self.anchor, VERSION)
    }
}

fn publish_grant(store: &Store, protected: &Path, anchor: &Anchor, version: u8) -> io::Result<()> {
    FileExt::try_lock_exclusive(&store.dir)?;
    store.verify()?;
    disjoint(protected, &anchor.primary)?;
    disjoint(protected, &anchor.common)?;
    let name = key(&anchor.primary)?;
    let names = store.recover_publication()?;
    let bytes = anchor.record.encode_version(version)?;
    for entry in &names {
        let contents = read_record(&store.dir, entry, true)?;
        let recorded = GrantRecord::decode_version(&contents, entry, version)?;
        let primary = Path::new(&recorded.primary);
        disjoint(protected, primary)?;
        disjoint(protected, &primary.join(".git"))?;
        if (entry == &name && contents != bytes)
            || (entry != &name
                && recorded.root_id == anchor.record.root_id
                && recorded.git_id == anchor.record.git_id)
        {
            return Err(refused(
                "approval identity or path changed; revoke it before trusting again",
            ));
        }
    }
    anchor.verify()?;
    store.verify()?;
    admission::check_enrollment(store, anchor)?;
    if names.contains(&name) {
        return store.sync_updates();
    }
    if names.len() == MAX_APPROVALS {
        return Err(refused("worktree approval store is full"));
    }
    store.publish(&name, &bytes)
}

/// A host consent candidate in an already active account. This API does not
/// activate admission or import any preparation-only permission.
pub struct PreparedActiveGrant<'a> {
    gate: &'a transition::TransitionGate,
    anchor: Anchor,
}

impl PreparedActiveGrant<'_> {
    pub fn primary(&self) -> &Path {
        &self.anchor.primary
    }
    pub fn common(&self) -> &Path {
        &self.anchor.common
    }

    pub fn grant(self) -> io::Result<()> {
        let (store, protected) = self.gate.active_registry()?;
        publish_grant(&store, &protected, &self.anchor, ACTIVE_VERSION)
    }
}

pub fn prepare_active_grant<'a>(
    gate: &'a transition::TransitionGate,
    primary: &Path,
) -> io::Result<PreparedActiveGrant<'a>> {
    let (_, protected) = gate.active_registry()?;
    disjoint(&protected, primary)?;
    disjoint(&protected, &primary.join(".git"))?;
    Ok(PreparedActiveGrant {
        gate,
        anchor: Anchor::open(primary, None)?,
    })
}

pub fn revoke_active(gate: &transition::TransitionGate, primary: &Path) -> io::Result<bool> {
    let (store, protected) = gate.active_registry()?;
    revoke_store(&store, &protected, primary, ACTIVE_VERSION)
}

/// Prepare an explicit host grant without creating any permission state.
pub fn prepare_grant(primary: &Path) -> io::Result<PreparedGrant> {
    prepare_from(&home()?, primary)
}

fn prepare_from(home: &Path, primary: &Path) -> io::Result<PreparedGrant> {
    let home_dir = trusted_directory(home, false)?;
    let proposed = home.join(CONTROL_DIR);
    disjoint(&proposed, primary)?;
    disjoint(&proposed, &primary.join(".git"))?;
    let anchor = Anchor::open(primary, None)?;
    Ok(PreparedGrant {
        home: home.to_owned(),
        home_dir,
        anchor,
    })
}

/// Revoke the original path's grant or locate it by the exact saved directory
/// identities when the repository has moved. Already-created containers are unaffected.
/// Returns whether a matching saved permission was removed.
pub fn revoke(primary: &Path) -> io::Result<bool> {
    revoke_from(&home()?, primary)
}

fn revoke_from(home: &Path, primary: &Path) -> io::Result<bool> {
    disjoint(&home.join(CONTROL_DIR), primary)?;
    let Some(store) = Store::open(home, false)? else {
        return Ok(false);
    };
    revoke_store(&store, &home.join(CONTROL_DIR), primary, VERSION)
}

fn revoke_store(store: &Store, protected: &Path, primary: &Path, version: u8) -> io::Result<bool> {
    let mut name = key(primary)?;
    FileExt::try_lock_exclusive(&store.dir)?;
    store.verify()?;
    disjoint(protected, primary)?;
    let names = store.recover_publication()?;
    // Revocation also permits removing an obsolete permission or stale identity.
    // The entry must still be a safe private file; never follow a symlink.
    let found = match read_record(&store.dir, &name, true) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut matched = None;
            if let Ok(anchor) = Anchor::open(primary, None) {
                for entry in names {
                    let record = GrantRecord::decode_version(
                        &read_record(&store.dir, &entry, true)?,
                        &entry,
                        version,
                    )?;
                    if record.root_id == anchor.record.root_id
                        && record.git_id == anchor.record.git_id
                    {
                        if matched.is_some() {
                            return Err(refused("ambiguous moved repository permission"));
                        }
                        matched = Some(entry);
                    }
                }
                anchor.verify()?;
            }
            if let Some(entry) = matched {
                name = entry;
                true
            } else {
                false
            }
        }
        Err(e) => return Err(e),
    };
    if found {
        unlink_at(&store.dir, &name)?;
    }
    store
        .sync_updates()
        .map_err(|e| io::Error::other(format!("worktree revocation durability uncertain: {e}")))?;
    Ok(found)
}

/// A pinned host approval, holding the registry's shared lock. Keep it until
/// mount admission settles. Directory descriptors and the registry lock do not
/// by themselves fence the pathname Docker will resolve.
pub struct MountApproval {
    store: Store,
    selection: MountSelection,
}

struct MountSelection {
    anchors: Vec<Anchor>,
    index: usize,
    linked: Option<LinkedSelection>,
}

struct LinkedSelection {
    checkout: PathBuf,
    selected: File,
    registration: Registration,
}

impl MountApproval {
    pub fn primary(&self) -> &Path {
        self.selection.primary()
    }
    pub fn common(&self) -> &Path {
        self.selection.common()
    }
    pub fn verify(&self) -> io::Result<()> {
        self.store.verify()?;
        self.selection.verify()?;
        self.store.verify()
    }
}

impl MountSelection {
    fn primary(&self) -> &Path {
        &self.anchors[self.index].primary
    }

    fn common(&self) -> &Path {
        &self.anchors[self.index].common
    }

    fn verify(&self) -> io::Result<()> {
        let Some(linked) = &self.linked else {
            return self.anchors[self.index].verify();
        };
        let backlink = format!("{}/.git", path_text(&linked.checkout)?);
        let admin_path = self
            .common()
            .join("worktrees")
            .join(&linked.registration.name);
        let expected = format!("gitdir: {}\n", path_text(&admin_path)?);
        let check_selected = || {
            verify_directory(&linked.checkout, &linked.selected, false)?;
            verify_directory(&admin_path, &linked.registration.admin, false)?;
            if read_record(&linked.selected, ".git", false)? != expected.as_bytes() {
                return Err(refused(
                    "forward record does not match approved Git registration",
                ));
            }
            Ok(())
        };
        check_selected()?;
        for (i, candidate) in self.anchors.iter().enumerate() {
            candidate.verify()?;
            match candidate.registration(&backlink)? {
                Some(current)
                    if i == self.index
                        && current.name == linked.registration.name
                        && same_file(&linked.registration.admin, &current.admin)? => {}
                None if i != self.index => {}
                _ => return Err(refused("worktree registration changed or became ambiguous")),
            }
        }
        check_selected()
    }
}

pub fn approved_mount(checkout: &Path) -> io::Result<Option<MountApproval>> {
    approved_mount_from(&home()?, checkout)
}

fn approved_mount_from(home: &Path, checkout: &Path) -> io::Result<Option<MountApproval>> {
    let protected = home.join(CONTROL_DIR);
    disjoint(&protected, checkout)?;
    let Some(store) = Store::open(home, false)? else {
        return Ok(None);
    };
    FileExt::try_lock_shared(&store.dir)?;
    let Some(selection) = select_mount(&store, &protected, checkout, VERSION)? else {
        return Ok(None);
    };
    Ok(Some(MountApproval { store, selection }))
}

// Caller retains the same store lock for selection and subsequent admission.
fn select_mount(
    store: &Store,
    protected: &Path,
    checkout: &Path,
    version: u8,
) -> io::Result<Option<MountSelection>> {
    store.verify()?;
    disjoint(protected, checkout)?;
    let result = match fs::symlink_metadata(checkout.join(".git")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => select_primary(store, protected, checkout, version),
        Ok(meta) if meta.is_file() => select_linked(store, protected, checkout, version),
        Ok(_) => Err(refused("unsafe checkout .git entry")),
    }?;
    if let Some(selection) = &result {
        selection.verify()?;
    }
    store.verify()?;
    Ok(result)
}

fn select_primary(
    store: &Store,
    protected: &Path,
    checkout: &Path,
    version: u8,
) -> io::Result<Option<MountSelection>> {
    let name = key(checkout)?;
    if !store.names()?.contains(&name) {
        return Ok(None);
    }
    let record =
        GrantRecord::decode_version(&read_record(&store.dir, &name, true)?, &name, version)?;
    let anchor = Anchor::open(checkout, Some(&record))?;
    disjoint(protected, &anchor.common)?;
    PiBinds::new(checkout, Some(&anchor.common)).map_err(io::Error::other)?;
    Ok(Some(MountSelection {
        anchors: vec![anchor],
        index: 0,
        linked: None,
    }))
}

#[cfg(test)]
fn approved_from(home: &Path, checkout: &Path) -> io::Result<Option<PathBuf>> {
    if !linked_candidate(checkout)? {
        return Ok(None);
    }
    Ok(approved_mount_from(home, checkout)?.map(|approval| approval.common().to_owned()))
}

#[cfg(test)]
fn linked_candidate(checkout: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(checkout.join(".git")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => Ok(false),
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(refused("unsafe checkout .git entry")),
    }
}

fn select_linked(
    store: &Store,
    protected: &Path,
    checkout: &Path,
    version: u8,
) -> io::Result<Option<MountSelection>> {
    path_text(checkout)?;
    let names = store.names()?;
    if names.is_empty() {
        return Ok(None);
    }
    let selected = trusted_directory(checkout, false)?;
    let backlink = format!("{}/.git", path_text(checkout)?);
    let mut anchors = Vec::new();
    let mut matched = None;
    for name in names {
        let contents = read_record(&store.dir, &name, true)?;
        let record = GrantRecord::decode_version(&contents, &name, version)?;
        let primary = Path::new(&record.primary);
        disjoint(protected, primary)?;
        // Reject an approved anchor whose layout would put host control state
        // inside the Git bind, independently of whether this checkout matches.
        disjoint(protected, &primary.join(".git"))?;
        let anchor = Anchor::open(primary, Some(&record))?;
        if let Some(registration) = anchor.registration(&backlink)? {
            if matched.is_some() {
                return Err(refused("ambiguous registered checkout"));
            }
            PiBinds::new(checkout, Some(&anchor.common)).map_err(io::Error::other)?;
            disjoint(checkout, &anchor.common)?;
            matched = Some((anchors.len(), registration));
        }
        anchors.push(anchor);
    }
    let Some((index, registration)) = matched else {
        return Ok(None);
    };
    Ok(Some(MountSelection {
        anchors,
        index,
        linked: Some(LinkedSelection {
            checkout: checkout.to_owned(),
            selected,
            registration,
        }),
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    dev: u64,
    ino: u64,
    birth_sec: u64,
    birth_nsec: u32,
}

impl Identity {
    pub(crate) fn capture(file: &File) -> io::Result<Self> {
        Self::from_metadata(&file.metadata()?)
    }

    fn from_metadata(meta: &Metadata) -> io::Result<Self> {
        // Directory ctime/mtime changes during normal Git activity. Birth time
        // distinguishes a replacement that reuses the same device/inode. If
        // the filesystem cannot supply it, do not persist that identity.
        let birth = meta
            .created()?
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let id = Self {
            dev: meta.dev(),
            ino: meta.ino(),
            birth_sec: birth.as_secs(),
            birth_nsec: birth.subsec_nanos(),
        };
        if !id.valid() {
            return Err(refused("directory birth identity unavailable"));
        }
        Ok(id)
    }

    pub(crate) fn valid(&self) -> bool {
        self.birth_nsec < 1_000_000_000 && (self.birth_sec != 0 || self.birth_nsec != 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantRecord {
    version: u8,
    permission: String,
    primary: String,
    root_id: Identity,
    git_id: Identity,
}

impl GrantRecord {
    fn encode_version(&self, version: u8) -> io::Result<Vec<u8>> {
        let mut record = self.clone();
        record.version = version;
        record.encode()
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_RECORD {
            return Err(refused("worktree approval record too long"));
        }
        Ok(bytes)
    }

    #[cfg(test)]
    fn decode(bytes: &[u8], name: &str) -> io::Result<Self> {
        Self::decode_version(bytes, name, VERSION)
    }

    fn decode_version(bytes: &[u8], name: &str, version: u8) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(bytes)
            .map_err(|_| refused("invalid worktree approval record"))?;
        if record.version != version
            || record.permission != PERMISSION
            || !record.root_id.valid()
            || !record.git_id.valid()
            || key(Path::new(&record.primary))? != name
            || record.encode()? != bytes
        {
            return Err(refused("invalid or incompatible worktree approval record"));
        }
        Ok(record)
    }
}

struct Anchor {
    primary: PathBuf,
    common: PathBuf,
    root: File,
    git: File,
    record: GrantRecord,
}

struct Registration {
    name: String,
    admin: File,
}

impl Anchor {
    fn open(primary: &Path, expected: Option<&GrantRecord>) -> io::Result<Self> {
        target(primary).map_err(io::Error::other)?;
        let common = primary.join(".git");
        target(&common).map_err(io::Error::other)?;
        let root = trusted_directory(primary, false)?;
        let root_id = Identity::capture(&root)?;
        if expected.is_some_and(|record| record.root_id != root_id) {
            return Err(refused("approved primary identity changed"));
        }
        let git = owned_child(&root, ".git")?;
        verify_directory(&common, &git, false)?;
        let git_id = Identity::capture(&git)?;
        let record = GrantRecord {
            version: expected.map_or(VERSION, |record| record.version),
            permission: PERMISSION.to_owned(),
            primary: path_text(primary)?.to_owned(),
            root_id,
            git_id,
        };
        // Do not inspect Git records if the directory at an approved path
        // has been replaced since consent was given.
        if expected.is_some_and(|expected| *expected != record) {
            return Err(refused("approved Git directory identity changed"));
        }
        check_common(&git)?;
        Ok(Self {
            primary: primary.to_owned(),
            common,
            root,
            git,
            record,
        })
    }

    fn verify(&self) -> io::Result<()> {
        let current = Self::open(&self.primary, Some(&self.record))?;
        if !same_file(&self.root, &current.root)? || !same_file(&self.git, &current.git)? {
            return Err(refused("approved repository identity changed"));
        }
        Ok(())
    }

    fn registration(&self, backlink: &str) -> io::Result<Option<Registration>> {
        let worktrees = match owned_child(&self.git, "worktrees") {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let mut matched = None;
        // Search only the approved Git directory. Even a well-formed forward
        // pointer from the selected workspace cannot choose what the host opens.
        for name in directory_names(&worktrees, MAX_REGISTRATIONS)? {
            let admin = owned_child(&worktrees, &name)?;
            let bytes = read_record(&admin, "gitdir", false)?;
            let reverse = line(&bytes)?;
            path_text(Path::new(reverse))?;
            if !reverse.ends_with("/.git") {
                return Err(refused("invalid reverse worktree registration"));
            }
            if reverse != backlink {
                continue;
            }
            if matched.is_some() {
                return Err(refused("ambiguous registered checkout"));
            }
            if read_record(&admin, "commondir", false)? != b"../..\n" {
                return Err(refused("unsupported worktree commondir"));
            }
            matched = Some(Registration { name, admin });
        }
        if !same_file(&worktrees, &owned_child(&self.git, "worktrees")?)? {
            return Err(refused("worktree registry changed"));
        }
        Ok(matched)
    }
}

fn check_common(git: &File) -> io::Result<()> {
    for name in ["gitdir", "commondir"] {
        match stat_at(git, name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(refused("expected a primary direct .git directory")),
        }
    }
    owned_child(git, "objects")?;
    owned_child(git, "refs")?;
    line(&read_record(git, "HEAD", false)?)?;
    Ok(())
}

struct Store {
    path: PathBuf,
    dir: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // Release the flock explicitly: another host thread may have forked
        // just before close, inheriting this descriptor briefly until exec.
        let _ = FileExt::unlock(&self.dir);
    }
}

impl Store {
    fn open(home: &Path, create: bool) -> io::Result<Option<Self>> {
        Self::open_under(home, trusted_directory(home, false)?, create)
    }

    fn open_under(home: &Path, mut dir: File, create: bool) -> io::Result<Option<Self>> {
        let path = home.join(CONTROL_DIR);
        for component in CONTROL_DIR.split('/') {
            let child = match open_at(&dir, component, DIRECTORY, 0) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    mkdir_at(&dir, component)?;
                    open_at(&dir, component, DIRECTORY, 0)?
                }
                result => result?,
            };
            check_directory(&child, component == "worktrees", component == "worktrees")?;
            if create {
                // A prior interrupted mkdir may have left a visible but not
                // durable name. Establish the parent barrier on retries, too.
                sync_directory_entry(&dir)?;
            }
            dir = child;
        }
        let store = Self { path, dir };
        store.verify()?;
        Ok(Some(store))
    }

    fn verify(&self) -> io::Result<()> {
        verify_directory(&self.path, &self.dir, true)
    }

    fn entries(&self) -> io::Result<(Vec<String>, Option<String>)> {
        self.bounded_entries(MAX_APPROVALS, MAX_RECORD, Some("uses"))
    }

    fn bounded_entries(
        &self,
        limit: usize,
        record_limit: usize,
        private_child: Option<&str>,
    ) -> io::Result<(Vec<String>, Option<String>)> {
        let is_hex = |name: &str, len| {
            name.len() == len
                && name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let mut names = Vec::new();
        let mut scratch = None;
        for name in directory_names(&self.dir, limit + 1 + usize::from(private_child.is_some()))? {
            if private_child == Some(name.as_str()) {
                check_directory(&owned_child(&self.dir, &name)?, true, true)?;
            } else if is_hex(&name, 64) {
                names.push(name);
            } else if name.strip_prefix(".new-").is_some_and(|n| is_hex(n, 32)) && scratch.is_none()
            {
                self.validate_scratch(&name, record_limit)?;
                scratch = Some(name);
            } else {
                return Err(refused("invalid worktree approval store entry"));
            }
        }
        if names.len() > limit {
            return Err(refused("oversized worktree approval store"));
        }
        Ok((names, scratch))
    }

    fn validate_scratch(&self, name: &str, limit: usize) -> io::Result<()> {
        let meta = stat_at(&self.dir, name)?;
        if meta.st_mode & libc::S_IFMT != libc::S_IFREG
            || meta.st_mode & 0o7177 != 0
            || meta.st_uid != uid()
            || meta.st_nlink != 1
            || meta.st_size < 0
            || meta.st_size as u64 > limit as u64
        {
            return Err(refused("unsafe abandoned worktree approval publication"));
        }
        Ok(())
    }

    fn names(&self) -> io::Result<Vec<String>> {
        Ok(self.entries()?.0)
    }

    // Called only with the exclusive store lock. A recognized scratch file
    // cannot be an approval; a previous interrupted writer never published it.
    fn recover_publication(&self) -> io::Result<Vec<String>> {
        self.recover_bounded(MAX_APPROVALS, MAX_RECORD, Some("uses"))
    }

    fn recover_bounded(
        &self,
        limit: usize,
        record_limit: usize,
        private_child: Option<&str>,
    ) -> io::Result<Vec<String>> {
        let (names, scratch) = self.bounded_entries(limit, record_limit, private_child)?;
        if let Some(name) = scratch {
            unlink_at(&self.dir, &name)?;
            self.sync_updates()?;
        }
        Ok(names)
    }

    fn sync_updates(&self) -> io::Result<()> {
        #[cfg(test)]
        if FAIL_NEXT_SYNC.with(|fail| fail.replace(false)) {
            return Err(io::Error::other("fixture directory sync failed"));
        }
        #[cfg(test)]
        if FAIL_SYNC_AFTER.with(|remaining| match remaining.get() {
            Some(0) => {
                remaining.set(None);
                true
            }
            Some(n) => {
                remaining.set(Some(n - 1));
                false
            }
            None => false,
        }) {
            return Err(io::Error::other("fixture delayed directory sync failed"));
        }
        self.dir.sync_all()?;
        self.verify()
    }

    fn publish(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.write_named(name, bytes, false)
    }

    // A monotonic state change cannot be rolled back by simply removing the
    // new file: doing so also loses the previously durable state. Keep the
    // visible replacement for a same-state durability retry on uncertainty.
    fn replace_state(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.write_named(name, bytes, true)
    }

    fn write_named(&self, name: &str, bytes: &[u8], replacement: bool) -> io::Result<()> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let scratch = format!(".new-{}", hex(&random));
        let mut file = open_at(
            &self.dir,
            &scratch,
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        let mut published = false;
        let result = (|| {
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            self.verify()?;
            #[cfg(test)]
            if replacement && FAIL_NEXT_REPLACEMENT.with(|flag| flag.replace(false)) {
                return Err(io::Error::other("fixture replacement failed before rename"));
            }
            // The exclusive directory lock serializes publication and prevents
            // replacing an existing grant between the prior scan and rename.
            rename_at(&self.dir, &scratch, name)?;
            published = true;
            let sync = || -> io::Result<()> {
                #[cfg(test)]
                if FAIL_NEXT_PUBLICATION_SYNC.with(|fail| fail.replace(false)) {
                    return Err(io::Error::other("fixture publication sync failed"));
                }
                #[cfg(test)]
                if FAIL_PUBLICATION_AFTER.with(|remaining| match remaining.get() {
                    Some(0) => {
                        remaining.set(None);
                        true
                    }
                    Some(n) => {
                        remaining.set(Some(n - 1));
                        false
                    }
                    None => false,
                }) {
                    return Err(io::Error::other("fixture delayed publication sync failed"));
                }
                self.dir.sync_all().and_then(|_| self.verify())
            };
            if let Err(e) = sync() {
                if replacement {
                    return Err(e);
                }
                // Retract only the file just published, while readers are still
                // locked out. A failed rollback is an uncertain outcome.
                let rollback = (|| {
                    let named = open_at(
                        &self.dir,
                        name,
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                        0,
                    )?;
                    if !same_file(&file, &named)? {
                        return Err(refused("new approval record changed"));
                    }
                    unlink_at(&self.dir, name)?;
                    self.dir.sync_all()
                })();
                rollback.map_err(|err| {
                    io::Error::other(format!("worktree grant outcome uncertain: {err}"))
                })?;
                return Err(e);
            }
            Ok(())
        })();
        if !published {
            unlink_at(&self.dir, &scratch)?;
        }
        result
    }
}

fn key(path: &Path) -> io::Result<String> {
    Ok(hex(&Sha256::digest(path_text(path)?.as_bytes())))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn path_text(path: &Path) -> io::Result<&str> {
    let text = path
        .to_str()
        .ok_or_else(|| refused("expected UTF-8 host path"))?;
    if !text.starts_with('/')
        || text.len() > MAX_RECORD
        || text.bytes().any(|b| b.is_ascii_control())
        || text[1..]
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(refused("expected canonical absolute host path"));
    }
    Ok(text)
}

fn disjoint(a: &Path, b: &Path) -> io::Result<()> {
    let contains = |root: &Path, path: &Path| match covers(root, path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result,
    };
    if contains(a, b)? || contains(b, a)? {
        return Err(refused(
            "worktree approval store or Git bind overlaps a checkout",
        ));
    }
    Ok(())
}

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn check_directory(file: &File, last: bool, private: bool) -> io::Result<()> {
    let meta = file.metadata()?;
    let sticky_parent = !last && meta.uid() == 0 && meta.mode() & 0o1000 != 0;
    if !meta.is_dir()
        || ![0, uid()].contains(&meta.uid())
        || (meta.mode() & 0o022 != 0 && !sticky_parent)
        || (last && meta.uid() != uid())
        || (private && meta.mode() & 0o7777 != 0o700)
    {
        return Err(refused("unsafe host directory ownership or mode"));
    }
    Ok(())
}

fn trusted_directory(path: &Path, private: bool) -> io::Result<File> {
    let text = path_text(path)?;
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY)
        .open("/")?;
    check_directory(&dir, false, false)?;
    let mut components = text[1..].split('/').peekable();
    while let Some(name) = components.next() {
        let last = components.peek().is_none();
        dir = open_at(&dir, name, DIRECTORY, 0)?;
        check_directory(&dir, last, private && last)?;
    }
    if fs::canonicalize(path)?.as_os_str() != path.as_os_str() {
        return Err(refused("host directory path is not canonical"));
    }
    Ok(dir)
}

fn owned_child(dir: &File, name: &str) -> io::Result<File> {
    let child = open_at(dir, name, DIRECTORY, 0)?;
    check_directory(&child, true, false)?;
    Ok(child)
}

fn same_metadata(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn same_file(a: &File, b: &File) -> io::Result<bool> {
    Ok(same_metadata(&a.metadata()?, &b.metadata()?))
}

fn verify_directory(path: &Path, pinned: &File, private: bool) -> io::Result<()> {
    if !same_file(pinned, &trusted_directory(path, private)?)? {
        return Err(refused("host directory identity changed"));
    }
    Ok(())
}

fn c_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name.contains('/') || name == ".." {
        return Err(refused("invalid host record name"));
    }
    CString::new(name).map_err(|_| refused("invalid host record name"))
}

fn open_at(parent: &File, name: &str, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    let name = c_name(name)?;
    // SAFETY: live parent descriptor, NUL-terminated name, and valid flag/mode
    // arguments. Ownership of a successful new descriptor passes to File.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn mkdir_at(parent: &File, name: &str) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: live descriptor and NUL-terminated name.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    Ok(())
}

fn stat_at(parent: &File, name: &str) -> io::Result<libc::stat> {
    let name = c_name(name)?;
    let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the output is writable and only accessed on success.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

fn unlink_at(parent: &File, name: &str) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: live descriptor, NUL-terminated name. No directory removal.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn rename_at(parent: &File, old: &str, new: &str) -> io::Result<()> {
    let old = c_name(old)?;
    let new = c_name(new)?;
    // SAFETY: live descriptor and two NUL-terminated names in the directory.
    if unsafe {
        libc::renameat(
            parent.as_raw_fd(),
            old.as_ptr(),
            parent.as_raw_fd(),
            new.as_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_record(dir: &File, name: &str, private: bool) -> io::Result<Vec<u8>> {
    read_record_bounded(dir, name, private, MAX_RECORD)
}

fn read_record_bounded(dir: &File, name: &str, private: bool, limit: usize) -> io::Result<Vec<u8>> {
    let named = stat_at(dir, name)?;
    if named.st_mode & libc::S_IFMT != libc::S_IFREG
        || named.st_nlink != 1
        || named.st_size < 0
        || named.st_size as u64 > limit as u64
    {
        return Err(refused("expected a small regular unlinked worktree record"));
    }
    let mut file = open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?;
    let before = file.metadata()?;
    let check = |meta: &Metadata| {
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == uid()
            && meta.len() <= limit as u64
            && (if private {
                meta.mode() & 0o7777 == 0o600
            } else {
                meta.mode() & 0o022 == 0
            })
    };
    if !check(&before) || named.st_dev as u64 != before.dev() || named.st_ino as u64 != before.ino()
    {
        return Err(refused(
            "unsafe worktree record ownership, mode or identity",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let named_after = stat_at(dir, name)?;
    if !check(&after)
        || bytes.len() as u64 != before.len()
        || before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || named_after.st_dev as u64 != after.dev()
        || named_after.st_ino as u64 != after.ino()
    {
        return Err(refused("worktree record changed while reading"));
    }
    Ok(bytes)
}

fn line(bytes: &[u8]) -> io::Result<&str> {
    let text = std::str::from_utf8(bytes).map_err(|_| refused("non-UTF-8 worktree record"))?;
    let value = text
        .strip_suffix('\n')
        .ok_or_else(|| refused("incomplete worktree record"))?;
    if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
        return Err(refused("invalid worktree record line"));
    }
    Ok(value)
}

fn directory_names(dir: &File, limit: usize) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    visit_directory_names(dir, |name| {
        if names.len() == limit {
            return Err(refused("invalid or oversized worktree registry"));
        }
        names.push(name.to_owned());
        Ok(())
    })?;
    Ok(names)
}

fn visit_directory_names(
    dir: &File,
    mut visit: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    // Open a new directory description: a dup would share the directory cursor
    // with earlier scans. fdopendir takes ownership on success.
    let fd = open_at(dir, ".", DIRECTORY, 0)?;
    let stream = unsafe { libc::fdopendir(fd.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _ = fd.into_raw_fd();
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: owns a live DIR pointer from fdopendir.
            unsafe { libc::closedir(self.0) };
        }
    }
    let stream = Stream(stream);
    loop {
        // SAFETY: errno is thread-local. Clearing it distinguishes end of
        // directory from readdir failure; the entry is valid until next call.
        let entry = unsafe {
            #[cfg(target_os = "linux")]
            {
                *libc::__errno_location() = 0;
            }
            #[cfg(target_os = "macos")]
            {
                *libc::__error() = 0;
            }
            libc::readdir(stream.0)
        };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(0) {
                break;
            }
            return Err(err);
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
            .to_str()
            .map_err(|_| refused("non-UTF-8 registry entry"))?;
        if matches!(name, "." | "..") {
            continue;
        }
        if name.bytes().any(|b| b.is_ascii_control()) {
            return Err(refused("invalid worktree registry entry"));
        }
        visit(name)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
    };

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
        primary: PathBuf,
        linked: PathBuf,
    }

    fn git(at: &Path, args: &[&str]) {
        // These are disposable repositories, not Git discovery from a checkout pointer.
        let output = Command::new("git")
            .current_dir(at)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init(path: &Path) {
        fs::create_dir(path).unwrap();
        git(path, &["init", "--quiet"]);
        git(
            path,
            &["commit", "--allow-empty", "--quiet", "-m", "fixture"],
        );
    }

    fn add_worktree(primary: &Path, path: &Path, branch: &str) {
        git(
            primary,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        );
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let home = root.join("home");
            fs::create_dir(&home).unwrap();
            let primary = root.join("primary");
            init(&primary);
            let linked = root.join("linked");
            add_worktree(&primary, &linked, "link");
            Self {
                _temp: temp,
                root,
                home,
                primary,
                linked,
            }
        }
        fn common(&self) -> PathBuf {
            self.primary.join(".git")
        }
        fn admin(&self) -> PathBuf {
            self.common().join("worktrees/linked")
        }
        fn store(&self) -> PathBuf {
            self.home.join(CONTROL_DIR)
        }
        fn active_gate(&self) -> transition::TransitionGate {
            let root = self.home.join(transition::ACTIVE_CONTROL_DIR);
            let registry = root.join("registry");
            fs::create_dir(&root).unwrap();
            fs::create_dir(&registry).unwrap();
            for path in [&root, &registry] {
                fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
            }
            let marker = root.join("active");
            fs::write(&marker, b"pithos-worktree-admission-v1\n").unwrap();
            fs::set_permissions(&marker, Permissions::from_mode(0o600)).unwrap();
            transition::TransitionGate::open_under(&self.home, false).unwrap()
        }
        fn grant(&self) {
            prepare_from(&self.home, &self.primary)
                .unwrap()
                .grant()
                .unwrap();
        }
        fn lookup(&self, checkout: &Path) -> io::Result<Option<PathBuf>> {
            approved_from(&self.home, checkout)
        }
        fn record(&self) -> PathBuf {
            fs::read_dir(self.store())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        }
    }

    #[test]
    fn active_pi_selection_uses_the_active_registry_until_admission_releases_it() {
        let f = Fixture::new();
        let gate = f.active_gate();
        f.grant();
        let select = |checkout: &Path| {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .select_pi(checkout)
                .unwrap()
        };
        assert!(select(&f.linked).common().is_none());
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let selection = select(&f.linked);
        assert_eq!(selection.common(), Some(f.common().as_path()));
        assert!(revoke_active(&gate, &f.primary).is_err());
        drop(selection);
        let future = f.root.join("future");
        add_worktree(&f.primary, &future, "future");
        assert_eq!(select(&future).common(), Some(f.common().as_path()));
        assert_eq!(select(&f.primary).common(), Some(f.common().as_path()));
        assert!(revoke_active(&gate, &f.primary).unwrap());
        assert!(select(&future).common().is_none());
    }

    #[test]
    fn active_raw_workspace_retains_create_transaction_without_shared_git_permission() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let select = |checkout: &Path| {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .select_ordinary_workspace(checkout)
                .unwrap()
        };
        let raw = select(&f.linked);
        assert!(raw.common().is_none());
        assert!(
            raw.reserve(
                &[
                    mounts::HostBind::same_path(&f.linked),
                    mounts::HostBind::same_path(&f.common())
                ],
                origin.clone()
            )
            .is_err()
        );
        assert!(
            select(&f.primary)
                .reserve(&[mounts::HostBind::same_path(&f.primary)], origin.clone())
                .is_err()
        );
        let binds = [mounts::HostBind::same_path(&f.linked)];
        let mut reserved = select(&f.linked).reserve(&binds, origin.clone()).unwrap();
        assert!(
            revoke_active(&gate, &f.primary).is_err(),
            "fence ordinary create and inspection too"
        );
        reserved.begin_create().unwrap();
        let id = "a".repeat(64);
        reserved.record_created(&id).unwrap();
        let mut pending = reserved.complete_creation(&binds, &binds).unwrap();
        assert!(pending.matches_created_id(&id));
        assert!(revoke_active(&gate, &f.primary).unwrap());
        pending
            .settle_closed(&origin, |args| {
                if args[0] == "info" {
                    Ok(b"daemon-1\n".to_vec())
                } else {
                    Ok(Vec::new())
                }
            })
            .unwrap();
    }

    #[test]
    fn active_control_paths_exclude_writable_binds_in_both_admission_orders() {
        let f = Fixture::new();
        let gate = f.active_gate();
        let root = f.primary.parent().unwrap();
        let area = root.join("area");
        let sibling = root.join("sibling");
        fs::create_dir(&area).unwrap();
        fs::create_dir(&sibling).unwrap();
        let control = area.join("config");
        fs::create_dir(&control).unwrap();
        let child = control.join("data");
        fs::create_dir(&child).unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
        let other = admission::EngineOrigin::new([8; 32], "daemon-two".into()).unwrap();
        let reserve =
            |binds: &[mounts::HostBind], controls: &[PathBuf], origin: &admission::EngineOrigin| {
                admission::AdmissionTxn::open_active(&gate)
                    .unwrap()
                    .reserve_helper_with_controls(binds, origin.clone(), controls)
            };
        let bind = mounts::HostBind::same_path(&area);
        let writer = reserve(std::slice::from_ref(&bind), &[], &origin)
            .unwrap()
            .retain_for_cleanup();
        assert!(reserve(&[], std::slice::from_ref(&control), &other).is_err());
        let unrelated = reserve(&[], std::slice::from_ref(&sibling), &other)
            .unwrap()
            .retain_for_cleanup();
        let unrelated_claim = unrelated.claim().to_owned();
        drop(unrelated);
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&unrelated_claim)
            .unwrap();
        let claim = writer.claim().to_owned();
        drop(writer);
        assert!(reserve(&[], std::slice::from_ref(&control), &other).is_err());
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&claim)
            .unwrap();
        let owner = reserve(&[], std::slice::from_ref(&control), &other)
            .unwrap()
            .retain_for_cleanup();
        assert!(reserve(std::slice::from_ref(&bind), &[], &origin).is_err());
        assert!(reserve(&[mounts::HostBind::same_path(&child)], &[], &origin).is_err());
        assert!(reserve(&[mounts::HostBind::same_path(&sibling)], &[], &origin).is_ok());
        let moved = root.join("moved-config");
        fs::rename(&control, &moved).unwrap();
        assert!(
            reserve(
                &[mounts::HostBind::same_path(&moved.join("data"))],
                &[],
                &origin
            )
            .is_err()
        );
        assert!(
            reserve(std::slice::from_ref(&bind), &[], &origin).is_err(),
            "saved naming route remains protected"
        );
        let claim = owner.claim().to_owned();
        drop(owner);
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&claim)
            .unwrap();
        assert!(reserve(std::slice::from_ref(&bind), &[], &origin).is_ok());
        assert!(reserve(&[mounts::HostBind::same_path(&moved)], &[moved], &origin).is_err());
    }

    #[test]
    fn broker_local_controls_reserve_planned_paths_in_both_admission_orders() {
        let f = Fixture::new();
        let gate = f.active_gate();
        let process_home = f.root.join("process-home");
        let selected = f.root.join("selected");
        fs::create_dir(&process_home).unwrap();
        fs::create_dir(&selected).unwrap();
        let broker = process_home.join(".pithos-broker");
        let config = selected.join("config.json");
        fs::write(&config, b"{}").unwrap();
        let controls = [broker.clone(), config.clone()];
        let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
        let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
        let reserve = || open().reserve_broker_controls(&controls);
        let writer = |path: &Path| {
            open().reserve_helper(&[mounts::HostBind::same_path(path)], origin.clone())
        };
        for path in [&process_home, &selected] {
            let pending = writer(path).unwrap().retain_for_cleanup();
            assert!(reserve().is_err());
            let claim = pending.claim().to_owned();
            drop(pending);
            open().settle_prepared_claim(&claim).unwrap();
        }
        let mut owner = reserve().expect("reserve early broker controls, including absent paths");
        let (store, _) = gate.active_registry().unwrap();
        let claim = owner.claim().to_owned();
        let marker = store.path.join("uses").join(&claim);
        let receipt = store.path.join("uses/receipts").join(&claim);
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(record["version"], 4);
        assert_eq!(record["kind"], "broker-controls-v1");
        assert!(record.get("origin").is_none() && record.get("binds").is_none());
        assert_eq!(
            fs::read(&receipt).unwrap(),
            b"broker-controls-prepared-v1\n"
        );
        assert!(!broker.exists());
        assert!(writer(&process_home).is_err());
        assert!(writer(&selected).is_err());
        assert!(writer(&f.linked).is_ok());
        let mut read_only = mounts::HostBind::same_path(&selected);
        read_only.writable = false;
        assert!(open().reserve_helper(&[read_only], origin.clone()).is_ok());
        let mut sibling_owner = reserve().unwrap();
        assert_eq!(
            sibling_owner.finish_without_use().unwrap(),
            admission::SettlementOutcome::Settled
        );
        assert!(open().recover_claim(&claim, &origin).is_err());
        assert!(open().settle_prepared_claim(&claim).is_err());
        assert_eq!(
            owner.finish_without_use().unwrap(),
            admission::SettlementOutcome::Settled
        );
        assert!(!marker.exists() && !receipt.exists());
        assert!(writer(&process_home).is_ok());
        assert!(writer(&selected).is_ok());
        assert_eq!(fs::read(&config).unwrap(), b"{}");
    }

    #[test]
    fn broker_local_controls_released_prepared_owner_is_not_container_recovery() {
        for missing_receipt in [false, true] {
            let f = Fixture::new();
            let gate = f.active_gate();
            let process_home = f.root.join("process-home");
            fs::create_dir(&process_home).unwrap();
            let broker = process_home.join(".pithos-broker");
            let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
            let local = open()
                .reserve_broker_controls(std::slice::from_ref(&broker))
                .unwrap();
            let (store, _) = gate.active_registry().unwrap();
            let claim = local.claim().to_owned();
            let marker = store.path.join("uses").join(&claim);
            let receipt = store.path.join("uses/receipts").join(&claim);
            let bytes = fs::read(&marker).unwrap();
            if missing_receipt {
                fs::remove_file(&receipt).unwrap();
            }
            let original_receipt = fs::read(&receipt).ok();
            drop(local);
            fs::create_dir(&broker).unwrap();
            let origin = admission::EngineOrigin::new([9; 32], "other-daemon".into()).unwrap();
            open().recover_released_prepared().unwrap();
            assert!(open().prove_prepared_for(&claim, Some(&origin)).is_err());
            assert!(open().settle_prepared_claim(&claim).is_err());
            assert!(open().settle_no_spawn_claim_for(&claim, &origin).is_err());
            assert!(open().recover_claim(&claim, &origin).is_err());
            assert!(
                open()
                    .confirm_settled_claim(&claim, &"f".repeat(64))
                    .is_err()
            );
            assert!(
                open()
                    .reserve_helper(&[mounts::HostBind::same_path(&broker)], origin.clone())
                    .is_err()
            );
            assert!(
                open()
                    .reserve_helper(&[mounts::HostBind::same_path(&f.linked)], origin)
                    .is_ok()
            );
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            assert_eq!(fs::read(&receipt).ok(), original_receipt);
        }
    }

    #[test]
    fn broker_local_controls_same_owner_retries_only_no_use_settlement() {
        for mode in ["contention", "terminal-sync", "marker-sync", "receipt-sync"] {
            let f = Fixture::new();
            let gate = f.active_gate();
            let control = f.root.join("broker-private");
            let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
            let mut local = open()
                .reserve_broker_controls(std::slice::from_ref(&control))
                .unwrap();
            let (store, _) = gate.active_registry().unwrap();
            let claim = local.claim().to_owned();
            let marker = store.path.join("uses").join(&claim);
            let receipt = store.path.join("uses/receipts").join(&claim);
            let held = (mode == "contention").then(open);
            match mode {
                "contention" => {}
                "terminal-sync" => fail_next_publication_sync(),
                "marker-sync" => fail_next_update_sync(),
                "receipt-sync" => FAIL_SYNC_AFTER.with(|remaining| remaining.set(Some(1))),
                _ => unreachable!(),
            }
            let outcome = local.finish_without_use();
            drop(held);
            match mode {
                "contention" | "terminal-sync" => {
                    assert!(matches!(
                        outcome,
                        Err(admission::SettlementError::NotConfirmed(_))
                    ));
                    assert!(marker.exists());
                    assert_eq!(
                        fs::read(&receipt).unwrap(),
                        if mode == "contention" {
                            b"broker-controls-prepared-v1\n".as_slice()
                        } else {
                            b"broker-controls-not-used-v1\n"
                        }
                    );
                }
                "marker-sync" => {
                    assert!(matches!(
                        outcome,
                        Err(admission::SettlementError::DeletionUncertain(_))
                    ));
                    assert!(!marker.exists());
                    assert_eq!(
                        fs::read(&receipt).unwrap(),
                        b"broker-controls-not-used-v1\n"
                    );
                }
                "receipt-sync" => {
                    assert_eq!(
                        outcome.unwrap(),
                        admission::SettlementOutcome::ReceiptCleanupPending
                    );
                    assert!(!marker.exists());
                    continue;
                }
                _ => unreachable!(),
            }
            assert_eq!(
                local.finish_without_use().unwrap(),
                admission::SettlementOutcome::Settled
            );
            assert!(!marker.exists() && !receipt.exists());
            assert!(!control.exists());
        }
    }

    #[test]
    fn broker_local_controls_refuses_inconsistent_live_settlement_evidence() {
        for mode in [
            "missing-receipt",
            "unattempted-terminal",
            "wrong-receipt",
            "changed-marker",
            "replaced-marker",
        ] {
            let f = Fixture::new();
            let gate = f.active_gate();
            let control = f.root.join("broker-private");
            let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
            let mut local = open()
                .reserve_broker_controls(std::slice::from_ref(&control))
                .unwrap();
            let (store, _) = gate.active_registry().unwrap();
            let claim = local.claim().to_owned();
            let marker = store.path.join("uses").join(&claim);
            let receipt = store.path.join("uses/receipts").join(&claim);
            let original_marker = fs::read(&marker).unwrap();
            let original_receipt = fs::read(&receipt).unwrap();
            match mode {
                "missing-receipt" => fs::remove_file(&receipt).unwrap(),
                "unattempted-terminal" => {
                    fs::write(&receipt, b"broker-controls-not-used-v1\n").unwrap()
                }
                "wrong-receipt" => fs::write(&receipt, b"prepared-v1\n").unwrap(),
                "changed-marker" => fs::write(&marker, b"{}").unwrap(),
                "replaced-marker" => {
                    fs::rename(&marker, f.root.join("old-marker")).unwrap();
                    fs::write(&marker, &original_marker).unwrap();
                    fs::set_permissions(&marker, Permissions::from_mode(0o600)).unwrap();
                }
                _ => unreachable!(),
            }
            let before = (fs::read(&marker).unwrap(), fs::read(&receipt).ok());
            assert!(
                matches!(
                    local.finish_without_use(),
                    Err(admission::SettlementError::NotConfirmed(_))
                ),
                "{mode}"
            );
            assert_eq!(
                (fs::read(&marker).unwrap(), fs::read(&receipt).ok()),
                before
            );
            if mode == "replaced-marker" {
                continue;
            }
            fs::write(&marker, &original_marker).unwrap();
            fs::write(&receipt, &original_receipt).unwrap();
            fs::set_permissions(&receipt, Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                local.finish_without_use().unwrap(),
                admission::SettlementOutcome::Settled
            );
            assert!(!marker.exists() && !receipt.exists() && !control.exists());
        }
    }

    #[test]
    fn local_app_stage_controls_share_both_admission_orders() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let stage = f.root.join("stage");
        let selected = f.root.join("selected");
        fs::create_dir(&stage).unwrap();
        fs::set_permissions(&stage, Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&selected).unwrap();
        let config = selected.join("config.json");
        fs::write(&config, b"{}").unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
        let other = admission::EngineOrigin::new([8; 32], "daemon-two".into()).unwrap();
        let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
        let reserve_stage =
            || open().reserve_local_app_stage(&stage, std::slice::from_ref(&config));
        let writer = |path: &Path| {
            open().reserve_helper(&[mounts::HostBind::same_path(path)], other.clone())
        };
        for path in [&stage, &selected] {
            let pending = writer(path).unwrap().retain_for_cleanup();
            assert!(reserve_stage().is_err());
            let claim = pending.claim().to_owned();
            drop(pending);
            open().settle_prepared_claim(&claim).unwrap();
        }
        let parent = open()
            .select_pi(&f.linked)
            .unwrap()
            .reserve(
                &[
                    mounts::HostBind::same_path(&f.linked),
                    mounts::HostBind::same_path(&f.common()),
                ],
                origin.clone(),
            )
            .unwrap()
            .retain_for_cleanup();
        let parent_receipt = parent.receipt_path();
        let parent_marker = parent_receipt
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(parent.claim());
        let before = (
            fs::read(&parent_marker).unwrap(),
            fs::read(&parent_receipt).unwrap(),
        );
        let mut local =
            reserve_stage().expect("compatible shared Git parent permits local stage reservation");
        let (store, _) = gate.active_registry().unwrap();
        let marker = store.path.join("uses").join(local.claim());
        let receipt = store.path.join("uses/receipts").join(local.claim());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(record["version"], 3);
        assert_eq!(record["kind"], "app-stage-v1");
        assert!(record.get("origin").is_none());
        assert!(record.get("binds").is_none());
        assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-prepared-v1\n");
        assert!(fs::read_dir(&stage).unwrap().next().is_none());
        assert!(writer(&stage).is_err());
        assert!(writer(&selected).is_err());
        let mut read_only = mounts::HostBind::same_path(&stage);
        read_only.writable = false;
        let read = open()
            .reserve_helper(&[read_only], other.clone())
            .unwrap()
            .retain_for_cleanup();
        let read_claim = read.claim().to_owned();
        drop(read);
        open().settle_prepared_claim(&read_claim).unwrap();
        assert!(writer(&f.linked).is_ok());
        assert_eq!(
            local.finish_without_stage().unwrap(),
            admission::SettlementOutcome::Settled
        );
        assert!(!marker.exists() && !receipt.exists());
        assert!(writer(&stage).is_ok());
        assert!(writer(&selected).is_ok());
        assert_eq!(
            (
                fs::read(parent_marker).unwrap(),
                fs::read(parent_receipt).unwrap()
            ),
            before
        );
    }

    #[test]
    fn local_app_stage_owns_one_created_child_until_explicit_cleanup() {
        let f = Fixture::new();
        let gate = f.active_gate();
        let stage = f.root.join("stage");
        fs::create_dir(&stage).unwrap();
        fs::set_permissions(&stage, Permissions::from_mode(0o700)).unwrap();
        let config = f.root.join("client.json");
        fs::write(&config, b"fixture").unwrap();
        let sibling = stage.join("unrelated");
        fs::create_dir(&sibling).unwrap();
        fs::write(sibling.join("data"), b"other stage").unwrap();
        let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
        let mut local = open()
            .reserve_local_app_stage(&stage, std::slice::from_ref(&config))
            .unwrap();
        let (store, _) = gate.active_registry().unwrap();
        let claim = local.claim().to_owned();
        let marker = store.path.join("uses").join(&claim);
        let receipt = store.path.join("uses/receipts").join(&claim);
        let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
        let writer =
            || open().reserve_helper(&[mounts::HostBind::same_path(&stage)], origin.clone());
        let child = local
            .create_stage_dir()
            .expect("durably open one fresh private stage")
            .to_owned();
        assert_eq!(child, stage.join(format!("pithos-image-{claim}")));
        assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-open-v1\n");
        assert_eq!(
            fs::metadata(&child).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert!(local.create_stage_dir().is_err());
        assert!(local.finish_without_stage().is_err());
        assert!(open().recover_claim(&claim, &origin).is_err());
        assert!(open().settle_prepared_claim(&claim).is_err());
        assert!(writer().is_err());
        fs::write(child.join("input"), b"fixture input").unwrap();
        assert_eq!(
            local.finish_cleaned_stage().unwrap(),
            admission::SettlementOutcome::Settled
        );
        assert!(!child.exists() && !marker.exists() && !receipt.exists());
        assert_eq!(fs::read(sibling.join("data")).unwrap(), b"other stage");
        assert_eq!(fs::read(config).unwrap(), b"fixture");
        assert!(writer().is_ok());
    }

    #[test]
    fn local_app_stage_released_owner_is_not_container_recovery_evidence() {
        for mode in ["prepared", "open", "client-open", "missing-receipt"] {
            let f = Fixture::new();
            let gate = f.active_gate();
            let stage = f.root.join("stage");
            fs::create_dir(&stage).unwrap();
            fs::set_permissions(&stage, Permissions::from_mode(0o700)).unwrap();
            let config = f.root.join("client.json");
            fs::write(&config, b"fixture").unwrap();
            let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
            let (store, _) = gate.active_registry().unwrap();
            let mut local = open().reserve_local_app_stage(&stage, &[config]).unwrap();
            let claim = local.claim().to_owned();
            let marker = store.path.join("uses").join(&claim);
            let receipt = store.path.join("uses/receipts").join(&claim);
            let child = if matches!(mode, "open" | "client-open") {
                Some(local.create_stage_dir().unwrap().to_owned())
            } else {
                None
            };
            if mode == "client-open" {
                local.begin_fixture_client().unwrap();
            }
            let bytes = fs::read(&marker).unwrap();
            if mode == "missing-receipt" {
                fs::remove_file(&receipt).unwrap();
            }
            let original_receipt = fs::read(&receipt).ok();
            drop(local);
            let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
            let helper = open()
                .reserve_helper(&[], origin.clone())
                .unwrap()
                .retain_for_cleanup();
            let helper_claim = helper.claim().to_owned();
            drop(helper);
            open().recover_released_prepared().unwrap();
            assert!(!store.path.join("uses").join(helper_claim).exists());
            assert!(open().prove_prepared_for(&claim, Some(&origin)).is_err());
            assert!(open().settle_prepared_claim(&claim).is_err());
            assert!(open().settle_no_spawn_claim_for(&claim, &origin).is_err());
            assert!(open().recover_claim(&claim, &origin).is_err());
            assert!(
                open()
                    .confirm_settled_claim(&claim, &"f".repeat(64))
                    .is_err()
            );
            assert!(
                open()
                    .reserve_helper(&[mounts::HostBind::same_path(&stage)], origin.clone())
                    .is_err()
            );
            assert!(
                open()
                    .reserve_helper(&[mounts::HostBind::same_path(&f.linked)], origin)
                    .is_ok()
            );
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            assert_eq!(fs::read(&receipt).ok(), original_receipt);
            if let Some(child) = child {
                assert!(child.is_dir());
            }
        }
    }

    #[test]
    fn local_app_stage_uncertain_open_and_cleanup_barriers_retain_exact_evidence() {
        for mode in [
            "open",
            "root-sync",
            "terminal-sync",
            "marker-sync",
            "receipt-sync",
        ] {
            let f = Fixture::new();
            let gate = f.active_gate();
            let stage = f.root.join("stage");
            fs::create_dir(&stage).unwrap();
            fs::set_permissions(&stage, Permissions::from_mode(0o700)).unwrap();
            let config = f.root.join("client.json");
            fs::write(&config, b"fixture").unwrap();
            let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
            let (store, _) = gate.active_registry().unwrap();
            let mut local = open().reserve_local_app_stage(&stage, &[config]).unwrap();
            let claim = local.claim().to_owned();
            let marker = store.path.join("uses").join(&claim);
            let receipt = store.path.join("uses/receipts").join(&claim);
            let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
            let writer =
                || open().reserve_helper(&[mounts::HostBind::same_path(&stage)], origin.clone());
            if mode == "open" {
                fail_next_publication_sync();
                assert!(local.create_stage_dir().is_err());
                assert!(fs::read_dir(&stage).unwrap().next().is_none());
                assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-open-v1\n");
                assert!(local.create_stage_dir().is_err());
                assert!(local.finish_without_stage().is_err());
                assert!(local.finish_cleaned_stage().is_err());
                assert!(marker.exists() && writer().is_err());
                continue;
            }
            let child = local.create_stage_dir().unwrap().to_owned();
            fs::write(child.join("data"), b"fixture").unwrap();
            match mode {
                "root-sync" => FAIL_NEXT_PARENT_SYNC.with(|fail| fail.set(true)),
                "terminal-sync" => fail_next_publication_sync(),
                "marker-sync" => fail_next_update_sync(),
                "receipt-sync" => FAIL_SYNC_AFTER.with(|remaining| remaining.set(Some(1))),
                _ => unreachable!(),
            }
            let outcome = local.finish_cleaned_stage();
            assert!(!child.exists());
            match mode {
                "root-sync" => {
                    assert!(matches!(
                        outcome,
                        Err(admission::SettlementError::NotConfirmed(_))
                    ));
                    assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-open-v1\n");
                    assert!(marker.exists() && writer().is_err());
                }
                "terminal-sync" => {
                    assert!(matches!(
                        outcome,
                        Err(admission::SettlementError::NotConfirmed(_))
                    ));
                    assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-cleaned-v1\n");
                    assert!(marker.exists() && writer().is_err());
                }
                "marker-sync" => {
                    assert!(matches!(
                        outcome,
                        Err(admission::SettlementError::DeletionUncertain(_))
                    ));
                    assert!(!marker.exists());
                    assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-cleaned-v1\n");
                }
                "receipt-sync" => {
                    assert_eq!(
                        outcome.unwrap(),
                        admission::SettlementOutcome::ReceiptCleanupPending
                    );
                    assert!(!marker.exists());
                    assert!(writer().is_ok());
                    continue;
                }
                _ => unreachable!(),
            }
            assert_eq!(
                local.finish_cleaned_stage().unwrap(),
                admission::SettlementOutcome::Settled,
                "{mode}"
            );
            assert!(!marker.exists() && !receipt.exists());
            assert!(writer().is_ok());
        }
    }

    #[test]
    fn local_app_stage_client_barrier_is_one_shot_and_separate_from_stage_cleanup() {
        for mode in ["acknowledged", "before-rename", "after-rename"] {
            let f = Fixture::new();
            let gate = f.active_gate();
            let stage = f.root.join("stage");
            fs::create_dir(&stage).unwrap();
            fs::set_permissions(&stage, Permissions::from_mode(0o700)).unwrap();
            let config = f.root.join("client.json");
            fs::write(&config, b"fixture").unwrap();
            let open = || admission::AdmissionTxn::open_active(&gate).unwrap();
            let (store, _) = gate.active_registry().unwrap();
            let mut local = open().reserve_local_app_stage(&stage, &[config]).unwrap();
            let claim = local.claim().to_owned();
            let marker = store.path.join("uses").join(&claim);
            let receipt = store.path.join("uses/receipts").join(&claim);
            let child = local.create_stage_dir().unwrap().to_owned();
            fs::write(child.join("input"), b"fixture").unwrap();
            match mode {
                "before-rename" => fail_next_replacement(),
                "after-rename" => fail_next_publication_sync(),
                _ => {}
            }
            let result = local.begin_fixture_client();
            assert_eq!(result.is_ok(), mode == "acknowledged", "{mode}: {result:?}");
            let expected: &[u8] = if mode == "before-rename" {
                b"app-stage-open-v1\n"
            } else {
                b"app-stage-client-open-v1\n"
            };
            assert_eq!(fs::read(&receipt).unwrap(), expected);
            assert!(local.begin_fixture_client().is_err());
            assert!(local.verify_stage().is_err());
            assert!(local.finish_staging().is_err());
            assert!(local.finish_cleaned_stage().is_err());
            assert!(local.finish_without_stage().is_err());
            let origin = admission::EngineOrigin::new([7; 32], "fixture-daemon".into()).unwrap();
            assert!(open().recover_claim(&claim, &origin).is_err());
            assert!(open().settle_no_spawn_claim_for(&claim, &origin).is_err());
            assert!(
                open()
                    .reserve_helper(&[mounts::HostBind::same_path(&stage)], origin)
                    .is_err()
            );
            assert!(child.exists() && marker.exists());
            // This fixture has made no local dispatch attempt. A later actual
            // process owner must instead retain and prove that exact closure.
            FAIL_NEXT_PARENT_SYNC.with(|fail| fail.set(true));
            assert!(local.finish_fixture_without_client().is_err());
            assert!(!child.exists() && marker.exists());
            assert_eq!(fs::read(&receipt).unwrap(), expected);
            assert!(local.begin_fixture_client().is_err());
            assert_eq!(
                local.finish_fixture_without_client().unwrap(),
                admission::SettlementOutcome::Settled
            );
            assert!(!child.exists() && !marker.exists() && !receipt.exists());
        }
    }

    #[test]
    fn active_missing_control_paths_are_anchored_without_excluding_siblings() {
        let f = Fixture::new();
        let gate = f.active_gate();
        let root = f.primary.parent().unwrap();
        let area = root.join("area");
        fs::create_dir(&area).unwrap();
        let sibling = area.join("sibling");
        fs::create_dir(&sibling).unwrap();
        let alias = root.join("area-alias");
        std::os::unix::fs::symlink(&area, &alias).unwrap();
        let missing = alias.join("future").join("config");
        let origin = admission::EngineOrigin::new([7; 32], "daemon-one".into()).unwrap();
        let reserve = |binds: &[mounts::HostBind], controls: &[PathBuf]| {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_helper_with_controls(binds, origin.clone(), controls)
        };
        let claim = reserve(&[], std::slice::from_ref(&missing))
            .unwrap()
            .retain_for_cleanup();
        assert!(!area.join("future").exists());
        assert!(reserve(&[mounts::HostBind::same_path(&area)], &[]).is_err());
        assert!(reserve(&[mounts::HostBind::same_path(&sibling)], &[]).is_ok());
        claim.verify_sources().unwrap();
        fs::create_dir_all(area.join("future").join("config")).unwrap();
        assert!(
            claim.verify_sources().is_err(),
            "materialization must not silently renew a frozen owner"
        );
        let moved = root.join("materialized-control-prefix");
        fs::rename(&area, &moved).unwrap();
        let child = moved.join("future/config/child");
        fs::create_dir(&child).unwrap();
        assert!(
            reserve(&[mounts::HostBind::same_path(&child)], &[]).is_err(),
            "retain the anchored relative control suffix after materialization and relocation"
        );
        assert!(reserve(&[mounts::HostBind::same_path(&moved.join("sibling"))], &[]).is_ok());
        fs::rename(&moved, &area).unwrap();
        let id = claim.claim().to_owned();
        drop(claim);
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&id)
            .unwrap();
        let writer = reserve(&[mounts::HostBind::same_path(&area)], &[])
            .unwrap()
            .retain_for_cleanup();
        let relocated = root.join("relocated");
        fs::rename(&area, &relocated).unwrap();
        assert!(
            reserve(&[], &[relocated.join("other-config")]).is_err(),
            "old writer directory identity persists across rename"
        );
        assert!(!relocated.join("other-config").exists());
        assert!(reserve(&[], &[alias.join("dangling-child")]).is_err());
        let file = root.join("regular-file");
        fs::write(&file, b"fixture").unwrap();
        assert!(reserve(&[], &[file.join("not-a-directory")]).is_err());
        let id = writer.claim().to_owned();
        drop(writer);
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&id)
            .unwrap();
        assert!(reserve(&[], &[relocated.join("other-config")]).is_ok());
    }

    #[test]
    fn active_helper_reservation_fences_even_a_complete_empty_host_bind_plan() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let reserve = |binds: &[mounts::HostBind]| {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_helper(binds, origin.clone())
        };
        assert!(
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(&[], Some(origin.clone()))
                .is_err()
        );
        assert!(reserve(&[mounts::HostBind::same_path(&f.common())]).is_err());
        let mut reserved = reserve(&[]).unwrap();
        let claim = reserved.claim().to_owned();
        assert!(revoke_active(&gate, &f.primary).is_err());
        reserved.begin_create().unwrap();
        reserved.record_created(&"a".repeat(64)).unwrap();
        assert!(revoke_active(&gate, &f.primary).is_err());
        assert!(
            reserved
                .complete_creation(&[], &[mounts::HostBind::same_path(&f.linked)])
                .is_err()
        );
        let pending = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .recover_claim(&claim, &origin)
            .unwrap();
        assert!(!pending.matches_created_id(&"a".repeat(64)));
        drop(pending);
        let mut reserved = reserve(&[]).unwrap();
        reserved.begin_create().unwrap();
        let id = "b".repeat(64);
        reserved.record_created(&id).unwrap();
        let mut pending = reserved.complete_creation(&[], &[]).unwrap();
        assert!(pending.matches_created_id(&id));
        pending.verify_sources().unwrap();
        assert!(revoke_active(&gate, &f.primary).unwrap());
        pending
            .settle_closed(&origin, |args| {
                if args[0] == "info" {
                    Ok(b"daemon-1\n".to_vec())
                } else {
                    Ok(Vec::new())
                }
            })
            .unwrap();
    }

    #[test]
    fn active_pi_admission_accepts_concurrent_exact_primary_and_linked_plans() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let primary = [
            mounts::HostBind::same_path(&f.primary),
            mounts::HostBind::same_path(&f.common()),
        ];
        let linked = [
            mounts::HostBind::same_path(&f.linked),
            mounts::HostBind::same_path(&f.common()),
        ];
        let mut reserved = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .select_pi(&f.primary)
            .unwrap()
            .reserve(&primary, origin.clone())
            .unwrap();
        assert!(revoke_active(&gate, &f.primary).is_err());
        reserved.begin_create().unwrap();
        reserved.record_created(&"a".repeat(64)).unwrap();
        let primary_owner = reserved.complete_creation(&primary, &primary).unwrap();
        assert!(
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(&primary, Some(origin.clone()))
                .is_err(),
            "ordinary admission cannot grant the nested Git layout"
        );
        let mut reserved = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .select_pi(&f.linked)
            .unwrap()
            .reserve(&linked, origin.clone())
            .unwrap();
        reserved.begin_create().unwrap();
        reserved.record_created(&"b".repeat(64)).unwrap();
        let linked_owner = reserved.complete_creation(&linked, &linked).unwrap();
        assert!(revoke_active(&gate, &f.primary).unwrap());
        drop((primary_owner, linked_owner));
    }

    #[test]
    fn ordinary_admission_cannot_request_the_approved_linked_git_bind() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let binds = [
            mounts::HostBind::same_path(&f.linked),
            mounts::HostBind::same_path(&f.common()),
        ];
        assert!(
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(&binds, Some(origin))
                .is_err()
        );
    }

    #[test]
    fn revocation_keeps_the_location_of_an_outstanding_admitted_git_bind_protected() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let linked = [
            mounts::HostBind::same_path(&f.linked),
            mounts::HostBind::same_path(&f.common()),
        ];
        let mut reserved = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .select_pi(&f.linked)
            .unwrap()
            .reserve(&linked, origin.clone())
            .unwrap();
        reserved.begin_create().unwrap();
        reserved.record_created(&"b".repeat(64)).unwrap();
        let mut owner = reserved.complete_creation(&linked, &linked).unwrap();
        assert!(revoke_active(&gate, &f.primary).unwrap());
        let reserve = |path: &Path| {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(&[mounts::HostBind::same_path(path)], Some(origin.clone()))
        };
        assert!(
            reserve(&f.primary).is_err(),
            "untrust does not waive the location protection of an outstanding bind"
        );
        reserve(&f.linked).unwrap().finish_no_spawn().unwrap();
        owner
            .settle_closed(&origin, |args| {
                Ok(if args[0] == "info" {
                    b"daemon-1\n".to_vec()
                } else {
                    Vec::new()
                })
            })
            .unwrap();
        reserve(&f.primary).unwrap().finish_no_spawn().unwrap();
    }

    #[test]
    fn failed_pi_creation_keeps_claim_recovery_available_without_start_authority() {
        let f = Fixture::new();
        let gate = f.active_gate();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let binds = [
            mounts::HostBind::same_path(&f.linked),
            mounts::HostBind::same_path(&f.common()),
        ];
        let reserve = || {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .select_pi(&f.linked)
                .unwrap()
                .reserve(&binds, origin.clone())
                .unwrap()
        };
        let prepared = reserve();
        let abandoned = prepared.abandon();
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&abandoned)
            .unwrap();
        let mut reserved = reserve();
        let claim = reserved.claim().to_owned();
        reserved.begin_create().unwrap();
        reserved.record_created(&"d".repeat(64)).unwrap();
        assert!(reserved.complete_creation(&binds, &binds[..1]).is_err());
        let mut recovered = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .recover_claim(&claim, &origin)
            .unwrap();
        assert!(recovered.begin_create().is_err());
        recovered
            .settle_closed(&origin, |args| {
                Ok(if args[0] == "info" {
                    b"daemon-1\n".to_vec()
                } else {
                    Vec::new()
                })
            })
            .unwrap();
        let prepared = reserve();
        let claim = prepared.abandon();
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .settle_prepared_claim(&claim)
            .unwrap();
    }

    #[test]
    fn active_enrollment_and_revocation_use_only_the_account_registry() {
        let f = Fixture::new();
        f.grant();
        let gate = f.active_gate();
        let preparation = fs::read(f.record()).unwrap();
        let origin = admission::EngineOrigin::new([6; 32], "daemon-1".into()).unwrap();
        let reserve = || {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(
                    &[mounts::HostBind::same_path(&f.primary)],
                    Some(origin.clone()),
                )
        };
        let mut prior = reserve().unwrap();
        assert!(
            prepare_active_grant(&gate, &f.primary)
                .unwrap()
                .grant()
                .is_err()
        );
        prior.finish_no_spawn().unwrap();
        prepare_active_grant(&gate, &f.primary)
            .unwrap()
            .grant()
            .unwrap();
        assert!(
            reserve().is_err(),
            "ordinary primary layout conflicts with active trust"
        );
        assert!(revoke_active(&gate, &f.primary).unwrap());
        reserve().unwrap().finish_no_spawn().unwrap();
        assert_eq!(fs::read(f.record()).unwrap(), preparation);
        assert!(!revoke_active(&gate, &f.primary).unwrap());
    }

    #[test]
    fn prepared_recovery_accepts_empty_interrupted_use_directory_initialization() {
        let f = Fixture::new();
        let gate = f.active_gate();
        let registry = f.home.join(transition::ACTIVE_CONTROL_DIR).join("registry");
        let uses = registry.join("uses");
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&uses).unwrap();
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .recover_released_prepared()
            .unwrap();
        assert!(!uses.join("receipts").exists());
        fs::write(uses.join("unexpected"), b"retained").unwrap();
        assert!(
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .recover_released_prepared()
                .is_err()
        );
        fs::remove_file(uses.join("unexpected")).unwrap();
        let mut pending = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap()),
            )
            .unwrap();
        assert!(uses.join("receipts").is_dir());
        pending.finish_no_spawn().unwrap();
    }

    #[test]
    fn released_prepared_recovery_preserves_live_and_uncertain_mount_owners() {
        let f = Fixture::new();
        let gate = f.active_gate();
        let origin = admission::EngineOrigin::new([7; 32], "daemon-1".into()).unwrap();
        let reserve = || {
            admission::AdmissionTxn::open_active(&gate)
                .unwrap()
                .reserve_with_origin(
                    &[mounts::HostBind::same_path(&f.primary)],
                    Some(origin.clone()),
                )
                .unwrap()
        };
        let live = reserve();
        let mut creating = reserve();
        creating.begin_create().unwrap();
        let mut created = reserve();
        created.begin_create().unwrap();
        created.record_created(&"a".repeat(64)).unwrap();
        let missing = reserve();
        fs::remove_file(missing.receipt_path()).unwrap();
        let prepared = reserve();
        let prepared_marker = prepared
            .receipt_path()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(prepared.claim());
        let prepared_receipt = prepared.receipt_path();
        let retained = [&live, &creating, &created, &missing].map(|p| {
            p.receipt_path()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(p.claim())
        });
        drop((creating, created, missing, prepared));
        admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .recover_released_prepared()
            .unwrap();
        assert!(!prepared_marker.exists());
        assert_eq!(fs::read(prepared_receipt).unwrap(), b"prepared-v1\n");
        assert!(retained.iter().all(|path| path.exists()));
        live.verify_sources().unwrap();
    }

    #[test]
    fn pending_ordinary_mount_prevents_enrollment_before_any_docker_spawn() {
        let f = Fixture::new();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
            .unwrap();
        assert!(!f.store().join(key(&f.primary).unwrap()).exists());
        pending.verify_sources().unwrap();
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
        pending.finish_no_spawn().unwrap();
        f.grant();
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
    }

    #[test]
    fn ordinary_admission_respects_existing_permission_and_unrelated_claims() {
        let f = Fixture::new();
        f.grant();
        let unrelated = f.root.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let mut ordinary = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&unrelated)])
            .unwrap();
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
                .is_err()
        );
        ordinary.finish_no_spawn().unwrap();
    }

    #[test]
    fn dropped_mount_owner_does_not_release_intent_or_forget_moved_directory_identity() {
        let f = Fixture::new();
        let pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
            .unwrap();
        let claim = pending.claim().to_owned();
        let moved = f.root.join("relocated-primary");
        fs::rename(&f.primary, &moved).unwrap();
        assert!(pending.verify_sources().is_err());
        drop(pending);
        assert!(f.store().join("uses").join(claim).is_file());
        assert!(prepare_from(&f.home, &moved).unwrap().grant().is_err());
        let unrelated = f.root.join("unrelated");
        init(&unrelated);
        prepare_from(&f.home, &unrelated).unwrap().grant().unwrap();
    }

    #[test]
    fn mount_intent_settlement_needs_private_full_id_and_original_daemon_absence() {
        for scenario in [
            "removed",
            "different-selection",
            "different-daemon",
            "changed-daemon",
            "present",
            "missing-receipt",
            "partial-receipt",
        ] {
            let f = Fixture::new();
            let original = admission::EngineOrigin::new([1; 32], "daemon-1".into()).unwrap();
            let mut pending = admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .reserve_with_origin(
                    &[mounts::HostBind::same_path(&f.primary)],
                    Some(original.clone()),
                )
                .unwrap();
            let marker = f.store().join("uses").join(pending.claim());
            let receipt = pending.receipt_path();
            let id = "a".repeat(64);
            pending.begin_create().unwrap();
            pending.record_created(&id).unwrap();
            if scenario == "missing-receipt" {
                fs::remove_file(&receipt).unwrap();
            } else if scenario == "partial-receipt" {
                fs::write(&receipt, &id[..12]).unwrap();
            }
            let observed = if scenario == "different-selection" {
                admission::EngineOrigin::new([2; 32], "daemon-1".into()).unwrap()
            } else {
                original
            };
            let mut info_calls = 0;
            let result = pending.settle_closed(&observed, |args| {
                if args == ["info", "--format", "{{.ID}}"] {
                    info_calls += 1;
                    if scenario == "different-daemon"
                        || (scenario == "changed-daemon" && info_calls == 2)
                    {
                        return Ok(b"daemon-2\n".to_vec());
                    }
                    return Ok(b"daemon-1\n".to_vec());
                }
                assert_eq!(
                    args,
                    [
                        "container",
                        "ls",
                        "--all",
                        "--no-trunc",
                        "--filter",
                        &format!("id={id}"),
                        "--format",
                        "{{.ID}}"
                    ]
                );
                Ok(if scenario == "present" {
                    format!("{id}\n").into_bytes()
                } else {
                    Vec::new()
                })
            });
            if scenario == "removed" {
                assert_eq!(result.unwrap(), admission::SettlementOutcome::Settled);
                assert_eq!(info_calls, 2);
                assert!(!marker.exists() && !receipt.exists());
                f.grant();
            } else {
                assert!(result.is_err(), "{scenario}");
                assert!(marker.exists(), "{scenario}");
                assert!(
                    prepare_from(&f.home, &f.primary).unwrap().grant().is_err(),
                    "{scenario}"
                );
            }
        }
    }

    #[test]
    fn live_owner_cannot_infer_confirmed_creation_from_an_unrecorded_receipt() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([4; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(origin.clone()),
            )
            .unwrap();
        fs::write(pending.receipt_path(), "e".repeat(64)).unwrap();
        let mut queried = false;
        let result = pending.settle_closed(&origin, |args| {
            queried = true;
            Ok(if args[0] == "info" {
                b"daemon-1\n".to_vec()
            } else {
                Vec::new()
            })
        });
        assert!(result.is_err());
        assert!(
            !queried,
            "an unconfirmed create must not reach the closure query"
        );
        assert!(f.store().join("uses").join(pending.claim()).exists());
    }

    #[test]
    fn live_owner_can_retry_the_creation_begin_barrier_before_any_spawn() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([9; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_with_origin(&[mounts::HostBind::same_path(&f.primary)], Some(origin))
            .unwrap();
        FAIL_NEXT_PUBLICATION_SYNC.with(|fail| fail.set(true));
        assert!(pending.begin_create().is_err());
        pending.begin_create().unwrap();
        assert!(
            pending.begin_create().is_err(),
            "a successful begin authorizes only one attempt"
        );
        pending.finish_no_spawn().unwrap();
    }

    #[test]
    fn confirmed_creation_receipt_can_retry_an_uncertain_publication_barrier() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([9; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(origin.clone()),
            )
            .unwrap();
        pending.begin_create().unwrap();
        let id = "d".repeat(64);
        FAIL_NEXT_PUBLICATION_SYNC.with(|fail| fail.set(true));
        assert!(pending.record_created(&id).is_err());
        pending.record_created(&id).unwrap();
        let claim = pending.claim().to_owned();
        drop(pending);
        let mut recovered = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .recover_claim(&claim, &origin)
            .unwrap();
        recovered
            .settle_closed(&origin, |args| {
                Ok(if args[0] == "info" {
                    b"daemon-1\n".to_vec()
                } else {
                    Vec::new()
                })
            })
            .unwrap();
    }

    #[test]
    fn released_created_claim_can_be_recovered_on_its_original_engine() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([9; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(origin.clone()),
            )
            .unwrap();
        let claim = pending.claim().to_owned();
        let id = "d".repeat(64);
        pending.begin_create().unwrap();
        pending.record_created(&id).unwrap();
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .recover_claim(&claim, &origin)
                .is_err(),
            "the live owner retains its claim"
        );
        drop(pending);
        let wrong = admission::EngineOrigin::new([8; 32], "daemon-1".into()).unwrap();
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .recover_claim(&claim, &wrong)
                .is_err()
        );
        let mut recovered = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .recover_claim(&claim, &origin)
            .unwrap();
        assert!(
            recovered.record_created(&id).is_err(),
            "recovery cannot become a new launch owner"
        );
        let query = |args: &[&str]| {
            if args[0] == "info" {
                Ok(b"daemon-1\n".to_vec())
            } else {
                assert_eq!(args[5], format!("id={id}"));
                Ok(Vec::new())
            }
        };
        assert_eq!(
            recovered.settle_closed(&origin, query).unwrap(),
            admission::SettlementOutcome::Settled
        );
        assert!(!f.store().join("uses").join(&claim).exists());
        f.grant();
    }

    #[test]
    fn released_prepared_claim_can_settle_without_docker_only_before_creation_begins() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([9; 32], "daemon-1".into()).unwrap();
        let reserve = || {
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .reserve_with_origin(
                    &[mounts::HostBind::same_path(&f.primary)],
                    Some(origin.clone()),
                )
                .unwrap()
        };
        let pending = reserve();
        let claim = pending.claim().to_owned();
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .settle_prepared_claim(&claim)
                .is_err()
        );
        drop(pending);
        assert_eq!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .settle_prepared_claim(&claim)
                .unwrap(),
            admission::SettlementOutcome::Settled
        );
        assert!(!f.store().join("uses").join(&claim).exists());
        let missing = reserve();
        let claim = missing.claim().to_owned();
        fs::remove_file(missing.receipt_path()).unwrap();
        drop(missing);
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .settle_prepared_claim(&claim)
                .is_err()
        );
        assert!(f.store().join("uses").join(&claim).exists());
        let mut creating = reserve();
        let claim = creating.claim().to_owned();
        assert!(creating.record_created(&"a".repeat(64)).is_err());
        creating.begin_create().unwrap();
        assert!(creating.begin_create().is_err());
        drop(creating);
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .settle_prepared_claim(&claim)
                .is_err()
        );
        assert!(f.store().join("uses").join(&claim).exists());
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
    }

    #[test]
    fn recovery_without_created_receipt_retains_the_unknown_claim() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([9; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(origin.clone()),
            )
            .unwrap();
        pending.begin_create().unwrap();
        let claim = pending.claim().to_owned();
        drop(pending);
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .recover_claim(&claim, &origin)
                .is_err()
        );
        assert!(f.store().join("uses").join(&claim).is_file());
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
    }

    #[test]
    fn mount_intent_owner_can_retry_observation_and_distinguish_deletion_barriers() {
        use admission::{SettlementError, SettlementOutcome};
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([3; 32], "daemon-1".into()).unwrap();
        let reserve = || {
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .reserve_with_origin(
                    &[mounts::HostBind::same_path(&f.primary)],
                    Some(origin.clone()),
                )
                .unwrap()
        };
        let mut pending = reserve();
        let receipt = pending.receipt_path();
        pending.begin_create().unwrap();
        pending.record_created(&"b".repeat(64)).unwrap();
        let query = |args: &[&str]| {
            Ok(if args[0] == "info" {
                b"daemon-1\n".to_vec()
            } else {
                Vec::new()
            })
        };
        let held = admission::AdmissionTxn::open(&f.home).unwrap();
        assert!(matches!(
            pending.settle_closed(&origin, query),
            Err(SettlementError::NotConfirmed(_))
        ));
        drop(held);
        assert!(matches!(
            pending.settle_closed(&origin, |_| Err(io::Error::other("lost observation"))),
            Err(SettlementError::NotConfirmed(_))
        ));
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(matches!(
            pending.settle_closed(&origin, query),
            Err(SettlementError::DeletionUncertain(_))
        ));
        assert!(
            receipt.exists(),
            "receipt retained until marker deletion durable"
        );
        assert_eq!(
            pending.settle_closed(&origin, query).unwrap(),
            SettlementOutcome::Settled
        );
        assert!(!receipt.exists());
        let mut pending = reserve();
        let marker = f.store().join("uses").join(pending.claim());
        pending.begin_create().unwrap();
        pending.record_created(&"c".repeat(64)).unwrap();
        FAIL_SYNC_AFTER.with(|remaining| remaining.set(Some(1)));
        assert_eq!(
            pending.settle_closed(&origin, query).unwrap(),
            SettlementOutcome::ReceiptCleanupPending
        );
        assert!(
            !marker.exists(),
            "receipt cleanup does not reverse durable settlement"
        );
        f.grant();
    }

    #[test]
    fn closed_mount_observation_does_not_hold_global_admission_lock() {
        let f = Fixture::new();
        let origin = admission::EngineOrigin::new([4; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(origin.clone()),
            )
            .unwrap();
        pending.begin_create().unwrap();
        pending.record_created(&"a".repeat(64)).unwrap();
        let unrelated = f.root.join("disjoint");
        fs::create_dir(&unrelated).unwrap();
        let mut observed = false;
        let outcome = pending
            .settle_closed(&origin, |args| {
                if args[0] == "container" {
                    let mut other = admission::AdmissionTxn::open(&f.home)?
                        .reserve_ordinary(&[mounts::HostBind::same_path(&unrelated)])?;
                    other.finish_no_spawn().unwrap();
                    observed = true;
                    Ok(Vec::new())
                } else {
                    Ok(b"daemon-1\n".to_vec())
                }
            })
            .unwrap();
        assert!(observed);
        assert_eq!(outcome, admission::SettlementOutcome::Settled);
        f.grant();
    }

    #[test]
    fn confirmed_no_spawn_can_retry_lock_and_deletion_sync() {
        let f = Fixture::new();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
            .unwrap();
        let held = admission::AdmissionTxn::open(&f.home).unwrap();
        assert!(pending.finish_no_spawn().is_err());
        drop(held);
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(pending.finish_no_spawn().is_err());
        pending.finish_no_spawn().unwrap();
        f.grant();
    }

    #[test]
    fn active_registry_refuses_preparation_record_schema() {
        let f = Fixture::new();
        f.grant();
        let root = f.home.join(transition::ACTIVE_CONTROL_DIR);
        let registry = root.join("registry");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&registry).unwrap();
        for path in [&root, &registry] {
            fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
        }
        let marker = root.join("active");
        fs::write(&marker, b"pithos-worktree-admission-v1\n").unwrap();
        fs::set_permissions(&marker, Permissions::from_mode(0o600)).unwrap();
        let name = key(&f.primary).unwrap();
        fs::copy(f.store().join(&name), registry.join(&name)).unwrap();
        let gate = transition::TransitionGate::open_under(&f.home, false).unwrap();
        let origin = admission::EngineOrigin::new([5; 32], "daemon-1".into()).unwrap();
        let result = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_with_origin(&[mounts::HostBind::same_path(&f.linked)], Some(origin));
        assert!(
            result.is_err(),
            "preparation records are not active permission records"
        );
    }

    #[test]
    fn active_admission_namespace_never_consumes_preparation_only_grants() {
        use transition::{ACTIVE_CONTROL_DIR, TransitionGate};
        let f = Fixture::new();
        f.grant();
        let root = f.home.join(ACTIVE_CONTROL_DIR);
        let registry = root.join("registry");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&registry).unwrap();
        for path in [&root, &registry] {
            fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
        }
        let marker = root.join("active");
        fs::write(&marker, b"pithos-worktree-admission-v1\n").unwrap();
        fs::set_permissions(&marker, Permissions::from_mode(0o600)).unwrap();
        let gate = TransitionGate::open_under(&f.home, false).unwrap();
        let origin = admission::EngineOrigin::new([5; 32], "daemon-1".into()).unwrap();
        let mut pending = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .reserve_with_origin(
                &[mounts::HostBind::same_path(&f.primary)],
                Some(origin.clone()),
            )
            .unwrap();
        let claim = pending.claim().to_owned();
        assert!(registry.join("uses").join(&claim).is_file());
        assert!(!f.store().join("uses").join(&claim).exists());
        pending.begin_create().unwrap();
        pending.record_created(&"f".repeat(64)).unwrap();
        drop(pending);
        let mut recovered = admission::AdmissionTxn::open_active(&gate)
            .unwrap()
            .recover_claim(&claim, &origin)
            .unwrap();
        recovered
            .settle_closed(&origin, |args| {
                Ok(if args[0] == "info" {
                    b"daemon-1\n".to_vec()
                } else {
                    Vec::new()
                })
            })
            .unwrap();
        assert!(!registry.join("uses").join(&claim).exists());
        assert!(
            f.lookup(&f.linked).unwrap().is_some(),
            "preparation record was not modified or promoted"
        );
    }

    #[test]
    fn unrelated_retained_mount_intents_do_not_exhaust_ordinary_admission() {
        let f = Fixture::new();
        let unrelated = f.root.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        for _ in 0..257 {
            let pending = admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .reserve_ordinary(&[mounts::HostBind::same_path(&unrelated)])
                .unwrap();
            drop(pending);
        }
        // Neither the count of unrelated outstanding claims nor lost local
        // owners proves a conflict with the primary.
        f.grant();
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&f.linked)])
            .unwrap();
        pending.finish_no_spawn().unwrap();
        assert_eq!(
            fs::read_dir(f.store().join("uses"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().len() == 64)
                .count(),
            257
        );
    }

    #[test]
    fn ordinary_reservation_refuses_invalid_existing_intent_without_any_grant() {
        let f = Fixture::new();
        let pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
            .unwrap();
        let marker = f.store().join("uses").join(pending.claim());
        fs::write(&marker, b"invalid intent").unwrap();
        drop(pending);
        assert!(
            admission::AdmissionTxn::open(&f.home)
                .unwrap()
                .reserve_ordinary(&[mounts::HostBind::same_path(&f.linked)])
                .is_err()
        );
    }

    #[test]
    fn reservation_retries_sync_existing_directory_entries_after_interrupted_initialization() {
        let f = Fixture::new();
        for _ in 0..2 {
            FAIL_NEXT_PARENT_SYNC.with(|fail| fail.set(true));
            assert!(admission::AdmissionTxn::open(&f.home).is_err());
            assert!(f.home.join(".config").is_dir());
            assert!(!f.home.join(".config/pithos").exists());
            assert!(!f.store().exists());
        }
        for _ in 0..2 {
            let txn = admission::AdmissionTxn::open(&f.home).unwrap();
            FAIL_NEXT_PARENT_SYNC.with(|fail| fail.set(true));
            assert!(
                txn.reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
                    .is_err()
            );
            assert!(f.store().join("uses").is_dir());
            assert!(!f.store().join("uses/receipts").exists());
        }
        let mut pending = admission::AdmissionTxn::open(&f.home)
            .unwrap()
            .reserve_ordinary(&[mounts::HostBind::same_path(&f.primary)])
            .unwrap();
        pending.finish_no_spawn().unwrap();
    }

    #[test]
    fn explicit_shared_grant_covers_current_and_future_registered_worktrees() {
        let f = Fixture::new();
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
        assert!(!f.store().exists());
        f.grant();
        let before = fs::read(f.record()).unwrap();
        assert_eq!(f.lookup(&f.primary).unwrap(), None);
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
        let future = f.root.join("later worktree");
        add_worktree(&f.primary, &future, "future");
        assert_eq!(f.lookup(&future).unwrap(), Some(f.common()));
        let unrelated = f.root.join("unrelated");
        init(&unrelated);
        let other = f.root.join("other");
        add_worktree(&unrelated, &other, "other");
        assert_eq!(f.lookup(&other).unwrap(), None);
        assert_eq!(fs::read(f.record()).unwrap(), before);
        revoke_from(&f.home, &f.primary).unwrap();
        assert_eq!(f.lookup(&future).unwrap(), None);
    }

    #[test]
    fn untrust_at_moved_primary_revokes_original_permission() {
        let f = Fixture::new();
        f.grant();
        let moved = f.root.join("moved-primary");
        fs::rename(&f.primary, &moved).unwrap();
        revoke_from(&f.home, &moved).unwrap();
        fs::rename(&moved, &f.primary).unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
    }

    #[test]
    fn abandoned_publication_is_not_permission_and_next_update_recovers() {
        let f = Fixture::new();
        f.grant();
        let partial = f.store().join(format!(".new-{}", "a".repeat(32)));
        fs::write(&partial, b"incomplete publication").unwrap();
        fs::set_permissions(&partial, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
        assert!(partial.exists(), "lookup must not mutate host state");
        f.grant();
        assert!(!partial.exists());
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
    }

    #[test]
    fn successful_update_retries_require_a_durability_barrier() {
        let f = Fixture::new();
        f.grant();
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
        f.grant();
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(
            revoke_from(&f.home, &f.primary)
                .unwrap_err()
                .to_string()
                .contains("durability uncertain")
        );
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
        FAIL_NEXT_SYNC.with(|fail| fail.set(true));
        assert!(revoke_from(&f.home, &f.primary).is_err());
        assert!(!revoke_from(&f.home, &f.primary).unwrap());
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
    }

    #[test]
    fn approved_primary_mount_holds_saved_identity_and_permission_until_release() {
        let f = Fixture::new();
        assert!(approved_mount_from(&f.home, &f.primary).unwrap().is_none());
        f.grant();
        let lease = approved_mount_from(&f.home, &f.primary).unwrap().unwrap();
        assert_eq!(lease.common(), f.common());
        lease.verify().unwrap();
        assert!(revoke_from(&f.home, &f.primary).is_err());
        drop(lease);
        assert!(revoke_from(&f.home, &f.primary).unwrap());
        assert!(approved_mount_from(&f.home, &f.primary).unwrap().is_none());
    }

    #[test]
    fn linked_mount_lease_rechecks_selected_registration_after_worktree_move() {
        let f = Fixture::new();
        f.grant();
        let approval = approved_mount_from(&f.home, &f.linked).unwrap().unwrap();
        assert_eq!(approval.primary(), f.primary);
        assert_eq!(approval.common(), f.common());
        assert!(revoke_from(&f.home, &f.primary).is_err());
        let moved = f.root.join("moved-worktree");
        git(
            &f.primary,
            &[
                "worktree",
                "move",
                f.linked.to_str().unwrap(),
                moved.to_str().unwrap(),
            ],
        );
        assert!(approval.verify().is_err());
        drop(approval);
        let new_approval = approved_mount_from(&f.home, &moved).unwrap().unwrap();
        assert_eq!(new_approval.common(), f.common());
        new_approval.verify().unwrap();
    }

    #[test]
    fn approval_can_precede_the_first_registration() {
        let f = Fixture::new();
        let ordinary = f.root.join("ordinary");
        init(&ordinary);
        prepare_from(&f.home, &ordinary).unwrap().grant().unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
        let later = f.root.join("first-worktree");
        add_worktree(&ordinary, &later, "first");
        assert_eq!(f.lookup(&later).unwrap(), Some(ordinary.join(".git")));
    }

    #[test]
    fn consent_cannot_apply_to_a_replaced_direct_git_directory() {
        let f = Fixture::new();
        let prepared = prepare_from(&f.home, &f.primary).unwrap();
        assert_eq!(prepared.primary(), f.primary);
        assert_eq!(prepared.common(), f.common());
        assert!(!f.store().exists(), "consent preparation must be read-only");
        fs::rename(f.common(), f.root.join("old-git")).unwrap();
        git(&f.primary, &["init", "--quiet"]);
        assert!(prepared.grant().is_err());
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
    }

    #[test]
    fn stale_approval_requires_revoke_before_enrolling_replacement() {
        let f = Fixture::new();
        f.grant();
        fs::rename(f.common(), f.root.join("old-git")).unwrap();
        git(&f.primary, &["init", "--quiet"]);
        assert!(f.lookup(&f.linked).is_err());
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
        revoke_from(&f.home, &f.primary).unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
        prepare_from(&f.home, &f.primary).unwrap().grant().unwrap();
    }

    #[test]
    fn forged_pointer_cannot_choose_unapproved_source_or_sibling() {
        let f = Fixture::new();
        f.grant();
        let sibling = f.root.join("sibling");
        add_worktree(&f.primary, &sibling, "sibling");
        let original = fs::read(f.linked.join(".git")).unwrap();
        fs::copy(sibling.join(".git"), f.linked.join(".git")).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        fs::write(f.linked.join(".git"), original).unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
        let fake = f.root.join("fake");
        fs::create_dir(&fake).unwrap();
        fs::copy(f.linked.join(".git"), fake.join(".git")).unwrap();
        assert_eq!(f.lookup(&fake).unwrap(), None);
        fs::write(f.admin().join("commondir"), "../other\n").unwrap();
        assert!(f.lookup(&f.linked).is_err());
    }

    #[test]
    fn duplicate_backlinks_fail_closed_across_approved_repositories() {
        let f = Fixture::new();
        f.grant();
        let other = f.root.join("other-primary");
        init(&other);
        let another = f.root.join("another");
        add_worktree(&other, &another, "another");
        prepare_from(&f.home, &other).unwrap().grant().unwrap();
        fs::copy(
            f.admin().join("gitdir"),
            other.join(".git/worktrees/another/gitdir"),
        )
        .unwrap();
        assert!(f.lookup(&f.linked).is_err());
    }

    #[test]
    fn unsafe_store_and_legacy_permission_cannot_grant_or_promote() {
        let f = Fixture::new();
        f.grant();
        let record = f.record();
        assert_eq!(
            fs::metadata(&record).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(f.store()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let original = fs::read(&record).unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&original).unwrap();
        legacy["version"] = 1.into();
        legacy.as_object_mut().unwrap().remove("permission");
        let legacy = serde_json::to_vec(&legacy).unwrap();
        fs::write(&record, &legacy).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
        assert_eq!(fs::read(&record).unwrap(), legacy);
        fs::write(&record, original).unwrap();
        let held = f.root.join("held-record");
        fs::rename(&record, &held).unwrap();
        symlink(&held, &record).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        assert_eq!(
            f.lookup(&f.primary).unwrap(),
            None,
            "ordinary checkout does not consult store"
        );
    }

    #[test]
    fn birth_identity_mismatch_is_not_refreshed_and_missing_primary_is_revocable() {
        let f = Fixture::new();
        f.grant();
        let file = f.record();
        let original = fs::read(&file).unwrap();
        let mut record = GrantRecord::decode(&original, &key(&f.primary).unwrap()).unwrap();
        record.git_id.birth_nsec = (record.git_id.birth_nsec + 1) % 1_000_000_000;
        let changed = record.encode().unwrap();
        fs::write(&file, &changed).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
        assert_eq!(fs::read(&file).unwrap(), changed);
        fs::rename(&f.primary, f.root.join("moved-primary")).unwrap();
        revoke_from(&f.home, &f.primary).unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), None);
    }

    #[test]
    fn busy_store_refuses_concurrent_admission_and_updates() {
        let f = Fixture::new();
        f.grant();
        let store = Store::open(&f.home, false).unwrap().unwrap();
        FileExt::try_lock_exclusive(&store.dir).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        assert!(prepare_from(&f.home, &f.primary).unwrap().grant().is_err());
        assert!(revoke_from(&f.home, &f.primary).is_err());
        drop(store);
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
    }

    #[test]
    fn bounded_records_and_registration_scan_reject_unsafe_inputs() {
        let f = Fixture::new();
        f.grant();
        let reverse = f.admin().join("gitdir");
        let original = fs::read(&reverse).unwrap();
        for malformed in [
            b"/elsewhere/../checkout/.git\n".as_slice(),
            b"/checkout/.git\r\n",
            b"/checkout/.git\n\n",
            b"/\xff/.git\n",
            &[b'x'; MAX_RECORD + 1],
        ] {
            fs::write(&reverse, malformed).unwrap();
            assert!(f.lookup(&f.linked).is_err());
        }
        fs::write(&reverse, original).unwrap();
        let hardlink = f.root.join("hardlink");
        fs::hard_link(&reverse, &hardlink).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        fs::remove_file(hardlink).unwrap();
        assert_eq!(f.lookup(&f.linked).unwrap(), Some(f.common()));
        for n in 0..MAX_REGISTRATIONS {
            fs::create_dir(f.common().join("worktrees").join(format!("extra-{n}"))).unwrap();
        }
        assert!(
            f.lookup(&f.linked)
                .unwrap_err()
                .to_string()
                .contains("oversized")
        );
    }

    #[test]
    fn store_overlap_and_indirect_primary_are_rejected() {
        let f = Fixture::new();
        assert!(prepare_from(&f.primary, &f.primary).is_err());
        assert!(!f.primary.join(CONTROL_DIR).exists());
        assert!(prepare_from(&f.home, &f.linked).is_err());
        let alias = f.root.join("alias");
        symlink(&f.primary, &alias).unwrap();
        assert!(prepare_from(&f.home, &alias).is_err());
        assert!(approved_from(&f.linked, &f.linked).is_err());
        assert!(!f.linked.join(CONTROL_DIR).exists());
        f.grant();
        let held_store = f.root.join("held-store");
        fs::rename(f.store(), &held_store).unwrap();
        symlink(&held_store, f.store()).unwrap();
        assert!(f.lookup(&f.linked).is_err());
        assert!(revoke_from(&f.home, &f.primary).is_err());
        fs::remove_file(f.store()).unwrap();
        fs::rename(&held_store, f.store()).unwrap();
        let held = f.root.join("held-admin");
        fs::rename(f.admin(), &held).unwrap();
        symlink(&held, f.admin()).unwrap();
        assert!(f.lookup(&f.linked).is_err());
    }
}
