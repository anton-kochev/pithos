//! Cooperative same-host-user home interlock, independent of Docker context.
//!
//! Legacy root is the explicit host `HOME/.pithos-home-leases`. Active
//! consumers use the protected account-wide admission root instead.
//! SHA-256 of the actual volume name deliberately conflates equal names across
//! daemons: ambient context must never decide whether two callers share a lock.
//! Trusted, stable host parents are required; hostile same-UID/root replacement
//! of paths is outside this cooperative lock's authority. No stale repair occurs.

use std::{io, path::Path};

/// Exclusive broker use plus durable outstanding-use evidence.
/// Drop releases the OS lock but deliberately preserves the marker.
#[must_use = "hold through all home consumers; explicitly finish only after settlement"]
pub struct HomeLease(imp::Use);

impl HomeLease {
    /// Acquire once, before broker preflight, at an explicit private host root.
    /// Refuses live holders and *any* outstanding marker, including crash debt.
    /// The host must supply the same stable root used by its legacy invocations;
    /// neither HOME nor Docker environment variables are read by this API.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn broker(root: &Path, volume: &super::VolumeName) -> io::Result<Self> {
        imp::Use::acquire(root, volume.as_str(), true, None).map(|(lease, _)| Self(lease))
    }

    /// Like [`Self::broker`], but can clear legacy debt left by released
    /// holders. The exclusive flock proves local owner exclusion, not consumer
    /// closure; legacy recovery also needs positive `mounted` absence. If any
    /// protected active-plain marker exists, refuse before the callback and
    /// preserve all debt for exact original-engine recovery. Returns the cleared count.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn broker_recovering(
        root: &Path,
        volume: &super::VolumeName,
        mounted: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<(Self, usize)> {
        let mut mounted = Some(mounted);
        let mut check = || mounted.take().map_or(Ok(true), |check| check());
        imp::Use::acquire(root, volume.as_str(), true, Some(&mut check))
            .map(|(lease, cleared)| (Self(lease), cleared))
    }

    /// Remove only this holder's marker and release its lock.
    ///
    /// The caller must positively establish completion of **all** home consumers
    /// (normal engine acknowledgement/reconciled owned resources). Local child
    /// death, timeout, cancellation or an uncertain daemon outcome is not proof.
    /// Validation errors preserve evidence; Drop never calls this method. A
    /// directory-sync error after the completed use's unlink can leave that
    /// marker's deletion non-durable (it may reappear after a host crash).
    pub fn finish(self) -> io::Result<()> {
        self.0.finish()
    }
}

/// Shared legacy use; other legacy callers remain concurrent, including nesting.
/// Existing valid markers do not block legacy use and are never cleared by it.
#[must_use = "hold through the home consumer; errors and Drop retain crash evidence"]
pub struct LegacyHomeUse(imp::Use);

impl LegacyHomeUse {
    /// Discover legacy host HOME; never consult Docker context for lock identity.
    pub fn acquire_current(volume: &str) -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("HOME is required for private home leases"))?;
        // A symlinked HOME ancestor must not lock users out of legacy runs.
        // The broker requires a canonical HOME, so both lanes share one root.
        let home = std::fs::canonicalize(home)?;
        Self::acquire(&home.join(".pithos-home-leases"), volume)
    }

    /// Acquire at an explicit host lease root (also useful for isolated callers).
    pub fn acquire(root: &Path, volume: &str) -> io::Result<Self> {
        imp::Use::acquire(root, volume, false, None).map(|(lease, _)| Self(lease))
    }

    /// Explicit positive completion; removes only this holder's marker.
    /// Helpers require successful CLI return. Interactive callers must exclude
    /// Docker errors 125–127, signals and unknown outcomes. This legacy client
    /// contract cannot prove every external daemon outcome; errors retain debt.
    pub fn finish(self) -> io::Result<()> {
        self.0.finish()
    }
}

/// Shared home marker for a future active plain owner. The exact claim
/// association is separate from ordinary legacy debt.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
pub(crate) struct ActivePlainHomeUse(imp::Use);

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(crate) struct HomeMarkerRef {
    root: std::path::PathBuf,
    volume: String,
    claim: String,
    exclusive: bool,
    identities: [crate::worktree_trust::Identity; 5],
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
impl ActivePlainHomeUse {
    pub(crate) fn acquire_in_account(
        gate: &crate::worktree_trust::transition::TransitionGate,
        volume: &super::VolumeName,
        claim: &str,
        exclusive: bool,
    ) -> io::Result<Self> {
        imp::Use::acquire_plain(&gate.active_home_root()?, volume.as_str(), claim, exclusive)
            .map(Self)
    }
    #[cfg(test)]
    pub(crate) fn acquire(
        root: &Path,
        volume: &super::VolumeName,
        claim: &str,
    ) -> io::Result<Self> {
        imp::Use::acquire_plain(root, volume.as_str(), claim, false).map(Self)
    }
    #[cfg(test)]
    pub(crate) fn fail_next_finish_sync() {
        imp::FAIL_NEXT_PROTECTED_FINISH_SYNC.set(true);
    }
    /// Only after positive closure of all associated home consumers and the
    /// corresponding mount settlement. Drop or a marker reference is not proof.
    pub(crate) fn finish(self) -> io::Result<()> {
        self.0.finish()
    }
    pub(crate) fn reference(
        &self,
        volume: &super::VolumeName,
        claim: &str,
    ) -> io::Result<HomeMarkerRef> {
        self.0.reference(volume.as_str(), claim)
    }
    /// Only for an exact never-reused claim whose run owner proved no final
    /// create. Capture an existing protected marker, holding exclusive volume
    /// ownership through publication. Missing state is not no-marker proof.
    pub(crate) fn associate_existing(
        root: &Path,
        volume: &super::VolumeName,
        claim: &str,
        publish: impl FnOnce(HomeMarkerRef) -> io::Result<()>,
    ) -> io::Result<()> {
        imp::Use::associate_existing_plain(root, volume.as_str(), claim, publish)
    }
    /// Caller must hold the associated closed plain-run record and have
    /// positively settled every consumer, not merely lost its local owner.
    pub(crate) fn recover_closed(reference: &HomeMarkerRef) -> io::Result<()> {
        imp::Use::recover_plain(reference)
    }
}

#[cfg(unix)]
mod imp {
    use fs2::FileExt;
    use sha2::{Digest, Sha256};
    use std::{
        fs::{self, File, Metadata, OpenOptions},
        io::{self, Write},
        os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        path::{Component, Path, PathBuf},
    };

    const MARKER: &[u8] = b"pithos-home-use-v1\noutstanding\n";
    const PLAIN_MARKER: &[u8] = b"pithos-plain-home-use-v1\noutstanding\n";
    const EXCLUSIVE_MARKER: &[u8] = b"pithos-exclusive-home-use-v1\noutstanding\n";

    #[cfg(test)]
    thread_local! {
        pub(super) static FAIL_NEXT_PROTECTED_FINISH_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn full_id(name: &str) -> bool {
        name.len() == 64
            && name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }
    fn exclusive_name(name: &str) -> bool {
        name.strip_prefix("exclusive-").is_some_and(full_id)
    }
    fn protected_name(name: &str) -> bool {
        name.strip_prefix("plain-").is_some_and(full_id) || exclusive_name(name)
    }
    fn protected_marker_name(claim: &str, exclusive: bool) -> String {
        format!("{}-{claim}", if exclusive { "exclusive" } else { "plain" })
    }
    fn protected_marker_bytes(exclusive: bool) -> &'static [u8] {
        if exclusive {
            EXCLUSIVE_MARKER
        } else {
            PLAIN_MARKER
        }
    }
    fn volume_key(volume: &str) -> String {
        Sha256::digest(volume.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn invalid() -> io::Error {
        io::Error::other("unsafe home lease state; explicit host recovery required")
    }
    fn uid() -> u32 {
        // SAFETY: geteuid has no pointer or lifetime preconditions.
        unsafe { libc::geteuid() }
    }
    fn same(a: &Metadata, b: &Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    fn private(meta: &Metadata, directory: bool) -> io::Result<()> {
        if meta.uid() != uid()
            || meta.mode() & 0o7777 != if directory { 0o700 } else { 0o600 }
            || if directory {
                !meta.is_dir()
            } else {
                !meta.is_file() || meta.nlink() != 1
            }
        {
            return Err(invalid());
        }
        Ok(())
    }
    fn open_file(path: &Path, create: bool) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        check_file(path, &file)?;
        Ok(file)
    }
    fn check_file(path: &Path, file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        private(&metadata, false)?;
        let binding = fs::symlink_metadata(path)?;
        private(&binding, false)?;
        if !same(&metadata, &binding) {
            return Err(invalid());
        }
        Ok(())
    }

    /// Validate markers; `refuse` rejects any. Returns the valid marker paths.
    fn check_markers(path: &Path, refuse: bool) -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if refuse {
                return Err(io::Error::other(
                    "outstanding home use; explicit host recovery required",
                ));
            }
            // A concurrent shared holder may finish its own marker. It may also
            // still be writing, so never infer completion from content/length.
            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            private(&meta, false)?;
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|s| full_id(s) || protected_name(s))
            {
                return Err(invalid());
            }
            found.push(entry.path());
        }
        Ok(found)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl super::HomeMarkerRef {
        pub(crate) fn validate(&self) -> io::Result<()> {
            if !full_id(&self.claim)
                || super::super::VolumeName::new(&self.volume).is_err()
                || !self
                    .root
                    .to_str()
                    .is_some_and(crate::broker::resources::absolute_path)
                || self.identities.iter().any(|id| !id.valid())
            {
                return Err(invalid());
            }
            Ok(())
        }
        pub(crate) fn matches(&self, root: &Path, volume: &str, claim: &str) -> bool {
            self.matches_class(root, volume, claim, false)
        }
        #[cfg(test)]
        pub(crate) fn matches_exclusive(&self, root: &Path, volume: &str, claim: &str) -> bool {
            self.matches_class(root, volume, claim, true)
        }
        fn matches_class(&self, root: &Path, volume: &str, claim: &str, exclusive: bool) -> bool {
            self.root == root
                && self.volume == volume
                && self.claim == claim
                && self.exclusive == exclusive
                && self.validate().is_ok()
        }
    }

    // Acquisition and exact recovery share the same parent requirements.
    // Never create or chmod parents while repairing private lease state.
    fn trusted_parent(root: &Path) -> io::Result<&Path> {
        if !root.is_absolute() {
            return Err(invalid());
        }
        let parent = root.parent().ok_or_else(invalid)?;
        let mut ancestor = PathBuf::new();
        for component in parent.components() {
            if !matches!(component, Component::RootDir | Component::Normal(_)) {
                return Err(invalid());
            }
            ancestor.push(component);
            if !fs::symlink_metadata(&ancestor)?.is_dir() {
                return Err(invalid());
            }
        }
        let metadata = fs::symlink_metadata(parent)?;
        if metadata.uid() != uid() || metadata.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        Ok(parent)
    }

    struct Directory {
        path: PathBuf,
        file: File,
    }
    impl Directory {
        fn open(path: &Path) -> io::Result<Self> {
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            Self::open_existing(path)
        }
        fn open_existing(path: &Path) -> io::Result<Self> {
            private(&fs::symlink_metadata(path)?, true)?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)?;
            let directory = Self {
                path: path.into(),
                file,
            };
            directory.check()?;
            Ok(directory)
        }
        fn check(&self) -> io::Result<()> {
            let metadata = self.file.metadata()?;
            let binding = fs::symlink_metadata(&self.path)?;
            private(&metadata, true)?;
            private(&binding, true)?;
            if !same(&metadata, &binding) {
                return Err(invalid());
            }
            Ok(())
        }
    }

    pub(super) struct Use {
        root: Directory,
        key: Directory,
        uses: Directory,
        lock: File,
        marker: File,
        marker_path: PathBuf,
    }
    impl Use {
        /// `recover` (exclusive only) answers whether a container still mounts
        /// the volume; it is asked only when dead holders left markers.
        pub(super) fn acquire(
            root: &Path,
            volume: &str,
            exclusive: bool,
            recover: Option<&mut dyn FnMut() -> io::Result<bool>>,
        ) -> io::Result<(Self, usize)> {
            Self::acquire_named(root, volume, exclusive, recover, None)
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub(super) fn acquire_plain(
            root: &Path,
            volume: &str,
            claim: &str,
            exclusive: bool,
        ) -> io::Result<Self> {
            if !full_id(claim) {
                return Err(invalid());
            }
            Self::acquire_named(root, volume, exclusive, None, Some(claim)).map(|(owner, _)| owner)
        }
        fn acquire_named(
            root: &Path,
            volume: &str,
            exclusive: bool,
            mut recover: Option<&mut dyn FnMut() -> io::Result<bool>>,
            claim: Option<&str>,
        ) -> io::Result<(Self, usize)> {
            if !(2..=255).contains(&volume.len())
                || !volume.as_bytes()[0].is_ascii_alphanumeric()
                || !volume
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                || !root.is_absolute()
            {
                return Err(invalid());
            }
            let parent = trusted_parent(root)?;
            let root = Directory::open(root)?;
            let key = Directory::open(&root.path.join(volume_key(volume)))?;
            // Check existing state before adding anything inside this key.
            for entry in fs::read_dir(&key.path)? {
                let entry = entry?;
                let name = entry.file_name();
                if name == "lease" {
                    let meta = fs::symlink_metadata(entry.path())?;
                    private(&meta, false)?;
                    if meta.len() != 0 {
                        return Err(invalid());
                    }
                } else if name == "uses" {
                    private(&fs::symlink_metadata(entry.path())?, true)?;
                    check_markers(&entry.path(), exclusive && recover.is_none())?;
                } else {
                    return Err(invalid());
                }
            }
            let uses = Directory::open(&key.path.join("uses"))?;
            let lock_path = key.path.join("lease");
            let lock = match open_file(&lock_path, true) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => open_file(&lock_path, false)?,
                Err(e) => return Err(e),
            };
            if lock.metadata()?.len() != 0 {
                return Err(invalid());
            }
            if exclusive {
                FileExt::try_lock_exclusive(&lock)?;
            } else {
                FileExt::try_lock_shared(&lock)?;
            }
            // Under the exclusive flock no live pithos holds this home, so any
            // marker is a dead holder's. Clear only on a positive "not mounted".
            let mut cleared = 0;
            match recover.as_mut().filter(|_| exclusive) {
                None => {
                    let outstanding = check_markers(&uses.path, exclusive)?;
                    if !exclusive
                        && outstanding.iter().any(|path| {
                            path.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(exclusive_name)
                        })
                    {
                        return Err(io::Error::other(
                            "outstanding exclusive home use; exact host recovery required",
                        ));
                    }
                }
                Some(mounted) => {
                    let stale = check_markers(&uses.path, false)?;
                    // A protected claim can refer to another Docker selection
                    // or an unresolved attach. Current-engine volume absence
                    // does not authorize deleting it or any sibling debt.
                    if stale.iter().any(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(protected_name)
                    }) {
                        return Err(io::Error::other(
                            "outstanding active plain home use; exact host recovery required",
                        ));
                    }
                    if !stale.is_empty() {
                        if mounted()? {
                            return Err(io::Error::new(
                                io::ErrorKind::ResourceBusy,
                                "home volume is still mounted by a container",
                            ));
                        }
                        for marker in &stale {
                            private(&fs::symlink_metadata(marker)?, false)?;
                            fs::remove_file(marker)?;
                        }
                        uses.file.sync_all()?;
                        cleared = stale.len();
                    }
                }
            }
            let name = match claim {
                Some(claim) => protected_marker_name(claim, exclusive),
                None => {
                    let mut random = [0_u8; 32];
                    getrandom::fill(&mut random).map_err(io::Error::other)?;
                    random.iter().map(|b| format!("{b:02x}")).collect()
                }
            };
            let marker_path = uses.path.join(name);
            let mut marker = open_file(&marker_path, true)?;
            marker.write_all(if claim.is_some() {
                protected_marker_bytes(exclusive)
            } else {
                MARKER
            })?;
            marker.sync_all()?;
            lock.sync_all()?;
            uses.file.sync_all()?;
            key.file.sync_all()?;
            root.file.sync_all()?;
            File::open(parent)?.sync_all()?;
            let value = Self {
                root,
                key,
                uses,
                lock,
                marker,
                marker_path,
            };
            value.check()?;
            Ok((value, cleared))
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub(super) fn reference(
            &self,
            volume: &str,
            claim: &str,
        ) -> io::Result<super::HomeMarkerRef> {
            use crate::worktree_trust::Identity;
            self.verify_protected_marker()?;
            let exclusive = self
                .marker_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(exclusive_name);
            if !full_id(claim)
                || self.key.path != self.root.path.join(volume_key(volume))
                || self.marker_path != self.uses.path.join(protected_marker_name(claim, exclusive))
            {
                return Err(invalid());
            }
            let reference = super::HomeMarkerRef {
                root: self.root.path.clone(),
                volume: volume.into(),
                claim: claim.into(),
                exclusive,
                identities: [
                    Identity::capture(&self.root.file)?,
                    Identity::capture(&self.key.file)?,
                    Identity::capture(&self.uses.file)?,
                    Identity::capture(&self.lock)?,
                    Identity::capture(&self.marker)?,
                ],
            };
            reference.validate()?;
            Ok(reference)
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub(super) fn associate_existing_plain(
            root: &Path,
            volume: &str,
            claim: &str,
            publish: impl FnOnce(super::HomeMarkerRef) -> io::Result<()>,
        ) -> io::Result<()> {
            use crate::worktree_trust::Identity;
            use std::io::Read;
            if !full_id(claim) || super::super::VolumeName::new(volume).is_err() {
                return Err(invalid());
            }
            let parent = trusted_parent(root)?.to_owned();
            if root.canonicalize()? != root {
                return Err(invalid());
            }
            let root = Directory::open_existing(root)?;
            let key = Directory::open_existing(&root.path.join(volume_key(volume)))?;
            let uses = Directory::open_existing(&key.path.join("uses"))?;
            let lock_path = key.path.join("lease");
            let lock = open_file(&lock_path, false)?;
            FileExt::try_lock_exclusive(&lock)?;
            let marker_path = uses.path.join(format!("plain-{claim}"));
            let marker = open_file(&marker_path, false)?;
            let check = || -> io::Result<()> {
                trusted_parent(&root.path)?;
                root.check()?;
                key.check()?;
                uses.check()?;
                check_file(&lock_path, &lock)?;
                check_file(&marker_path, &marker)?;
                if lock.metadata()?.len() != 0
                    || marker.metadata()?.len() != PLAIN_MARKER.len() as u64
                {
                    return Err(invalid());
                }
                Ok(())
            };
            check()?;
            let mut content = Vec::new();
            (&marker)
                .take(PLAIN_MARKER.len() as u64 + 1)
                .read_to_end(&mut content)?;
            if content != PLAIN_MARKER {
                return Err(invalid());
            }
            marker.sync_all()?;
            lock.sync_all()?;
            uses.file.sync_all()?;
            key.file.sync_all()?;
            root.file.sync_all()?;
            File::open(parent)?.sync_all()?;
            check()?;
            let reference = super::HomeMarkerRef {
                root: root.path.clone(),
                volume: volume.into(),
                claim: claim.into(),
                exclusive: false,
                identities: [
                    Identity::capture(&root.file)?,
                    Identity::capture(&key.file)?,
                    Identity::capture(&uses.file)?,
                    Identity::capture(&lock)?,
                    Identity::capture(&marker)?,
                ],
            };
            reference.validate()?;
            publish(reference)?;
            FileExt::unlock(&lock)
        }

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub(super) fn recover_plain(reference: &super::HomeMarkerRef) -> io::Result<()> {
            use crate::worktree_trust::Identity;
            reference.validate()?;
            trusted_parent(&reference.root)?;
            // Never initialize a missing root, directory or lock during
            // recovery. It would not establish continuity of the old lease.
            if reference.root.canonicalize()? != reference.root {
                return Err(invalid());
            }
            let root = Directory::open_existing(&reference.root)?;
            let key = Directory::open_existing(&root.path.join(volume_key(&reference.volume)))?;
            let uses = Directory::open_existing(&key.path.join("uses"))?;
            let lock_path = key.path.join("lease");
            let lock = open_file(&lock_path, false)?;
            FileExt::try_lock_exclusive(&lock)?;
            let check = || -> io::Result<()> {
                trusted_parent(&reference.root)?;
                root.check()?;
                key.check()?;
                uses.check()?;
                check_file(&lock_path, &lock)?;
                if lock.metadata()?.len() != 0
                    || [
                        Identity::capture(&root.file)?,
                        Identity::capture(&key.file)?,
                        Identity::capture(&uses.file)?,
                        Identity::capture(&lock)?,
                    ] != reference.identities[..4]
                {
                    return Err(invalid());
                }
                Ok(())
            };
            check()?;
            let marker_path = uses
                .path
                .join(protected_marker_name(&reference.claim, reference.exclusive));
            match open_file(&marker_path, false) {
                Ok(marker) => {
                    if Identity::capture(&marker)? != reference.identities[4] {
                        return Err(invalid());
                    }
                    check_file(&marker_path, &marker)?;
                    use std::io::Read;
                    let expected = protected_marker_bytes(reference.exclusive);
                    let mut bytes = Vec::new();
                    (&marker)
                        .take(expected.len() as u64 + 1)
                        .read_to_end(&mut bytes)?;
                    if bytes != expected {
                        return Err(invalid());
                    }
                    fs::remove_file(&marker_path)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            // The record supplies positive closure; absence only permits
            // retrying this already authorized deletion's durability barrier.
            uses.file.sync_all()?;
            check()?;
            FileExt::unlock(&lock)?;
            Ok(())
        }

        fn check(&self) -> io::Result<()> {
            self.root.check()?;
            self.key.check()?;
            self.uses.check()?;
            check_file(&self.key.path.join("lease"), &self.lock)?;
            check_file(&self.marker_path, &self.marker)
        }

        fn verify_protected_marker(&self) -> io::Result<()> {
            trusted_parent(&self.root.path)?;
            self.check()?;
            let name = self
                .marker_path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(invalid)?;
            if !protected_name(name) || self.lock.metadata()?.len() != 0 {
                return Err(invalid());
            }
            let expected = protected_marker_bytes(exclusive_name(name));
            if self.marker.metadata()?.len() != expected.len() as u64 {
                return Err(invalid());
            }
            let mut bytes = vec![0; expected.len()];
            std::os::unix::fs::FileExt::read_exact_at(&self.marker, &mut bytes, 0)?;
            if bytes != expected {
                return Err(invalid());
            }
            Ok(())
        }

        pub(super) fn finish(self) -> io::Result<()> {
            if self
                .marker_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(protected_name)
            {
                self.verify_protected_marker()?;
            } else {
                self.check()?;
            }
            fs::remove_file(&self.marker_path)?;
            #[cfg(test)]
            if self
                .marker_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(protected_name)
                && FAIL_NEXT_PROTECTED_FINISH_SYNC.replace(false)
            {
                return Err(io::Error::other("fixture home marker sync failure"));
            }
            self.uses.file.sync_all()
            // Files close here: only after positive completion and durable unlink.
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod active_tests {
    use super::*;
    use std::{cell::Cell, fs};

    #[test]
    fn active_home_owners_share_one_account_volume_interlock() {
        use crate::worktree_trust::transition::{ACTIVE_CONTROL_DIR, TransitionGate};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let first = TransitionGate::active_fixture(&root).unwrap();
        let second = TransitionGate::reopen_active_fixture(&root).unwrap();
        let volume = super::super::VolumeName::new("pithos-home-demo").unwrap();
        let other = super::super::VolumeName::new("other-home").unwrap();
        let shared =
            ActivePlainHomeUse::acquire_in_account(&first, &volume, &"a".repeat(64), false)
                .unwrap();
        let reference = shared.reference(&volume, &"a".repeat(64)).unwrap();
        assert_eq!(
            reference.root,
            root.join(ACTIVE_CONTROL_DIR).join("home-leases")
        );
        let shared2 =
            ActivePlainHomeUse::acquire_in_account(&second, &volume, &"b".repeat(64), false)
                .unwrap();
        assert!(
            ActivePlainHomeUse::acquire_in_account(&second, &volume, &"c".repeat(64), true)
                .is_err()
        );
        ActivePlainHomeUse::acquire_in_account(&second, &other, &"d".repeat(64), true)
            .unwrap()
            .finish()
            .unwrap();
        shared2.finish().unwrap();
        drop(shared);
        assert!(
            ActivePlainHomeUse::acquire_in_account(&second, &volume, &"c".repeat(64), true)
                .is_err(),
            "released local lock does not clear debt"
        );
        ActivePlainHomeUse::recover_closed(&reference).unwrap();
        let exclusive =
            ActivePlainHomeUse::acquire_in_account(&second, &volume, &"c".repeat(64), true)
                .unwrap();
        assert!(
            ActivePlainHomeUse::acquire_in_account(&first, &volume, &"e".repeat(64), false)
                .is_err()
        );
        let reference = exclusive.reference(&volume, &"c".repeat(64)).unwrap();
        drop(exclusive);
        assert!(
            ActivePlainHomeUse::acquire_in_account(&first, &volume, &"e".repeat(64), false)
                .is_err(),
            "released exclusive debt must still prevent shared home use"
        );
        ActivePlainHomeUse::recover_closed(&reference).unwrap();
        ActivePlainHomeUse::acquire_in_account(&first, &volume, &"e".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
        assert!(!root.join(".pithos-home-leases").exists());
    }

    #[test]
    fn exact_plain_home_recovery_requires_the_same_trusted_parent_policy() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let root = parent.join("leases");
        let volume = super::super::VolumeName::new("pithos-home-demo").unwrap();
        let claim = "a".repeat(64);
        let owner = ActivePlainHomeUse::acquire(&root, &volume, &claim).unwrap();
        let reference = owner.reference(&volume, &claim).unwrap();
        drop(owner);
        let key = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        let marker = key.join("uses").join(format!("plain-{claim}"));
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o770)).unwrap();
        let refused = ActivePlainHomeUse::recover_closed(&reference).is_err();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(refused);
        assert!(marker.is_file());
        ActivePlainHomeUse::recover_closed(&reference).unwrap();
        assert!(!marker.exists());
    }

    #[test]
    fn exact_closed_plain_home_recovery_keeps_other_debt_and_refuses_replaced_marker() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("leases");
        let volume = super::super::VolumeName::new("pithos-home-demo").unwrap();
        let claim = "a".repeat(64);
        let owner = ActivePlainHomeUse::acquire(&root, &volume, &claim).unwrap();
        let reference = owner.reference(&volume, &claim).unwrap();
        assert!(owner.reference(&volume, &"b".repeat(64)).is_err());
        let key = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        let uses = key.join("uses");
        let marker = uses.join(format!("plain-{claim}"));
        assert!(ActivePlainHomeUse::recover_closed(&reference).is_err());
        drop(owner);
        let concurrent = LegacyHomeUse::acquire(&root, volume.as_str()).unwrap();
        assert!(ActivePlainHomeUse::recover_closed(&reference).is_err());
        drop(concurrent);
        ActivePlainHomeUse::recover_closed(&reference).unwrap();
        ActivePlainHomeUse::recover_closed(&reference).unwrap();
        assert!(!marker.exists());
        assert_eq!(fs::read_dir(&uses).unwrap().count(), 1);
        let owner = ActivePlainHomeUse::acquire(&root, &volume, &"b".repeat(64)).unwrap();
        let reference = owner.reference(&volume, &"b".repeat(64)).unwrap();
        let marker = uses.join(format!("plain-{}", "b".repeat(64)));
        drop(owner);
        let replacement = uses.join("replacement");
        fs::write(&replacement, b"fixture").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&replacement, &marker).unwrap();
        assert!(ActivePlainHomeUse::recover_closed(&reference).is_err());
        assert_eq!(fs::read(&marker).unwrap(), b"fixture");
        assert_eq!(fs::read_dir(&uses).unwrap().count(), 2);
    }

    #[test]
    fn protected_plain_home_debt_is_not_bulk_cleared_by_broker_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("leases");
        let volume = super::super::VolumeName::new("pithos-home-demo").unwrap();
        let claim = "a".repeat(64);
        let protected = ActivePlainHomeUse::acquire(&root, &volume, &claim).unwrap();
        let key = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        let uses = key.join("uses");
        let marker = uses.join(format!("plain-{claim}"));
        assert!(marker.is_file());
        LegacyHomeUse::acquire(&root, volume.as_str())
            .unwrap()
            .finish()
            .unwrap();
        assert!(HomeLease::broker(&root, &volume).is_err());
        assert!(marker.is_file());
        drop(protected);
        drop(LegacyHomeUse::acquire(&root, volume.as_str()).unwrap());
        let called = Cell::new(false);
        assert!(
            HomeLease::broker_recovering(&root, &volume, || {
                called.set(true);
                Ok(false)
            })
            .is_err()
        );
        assert!(!called.get());
        assert_eq!(fs::read_dir(&uses).unwrap().count(), 2);
        assert!(marker.is_file());
        assert!(ActivePlainHomeUse::acquire(&root, &volume, &claim).is_err());
        let other = "b".repeat(64);
        ActivePlainHomeUse::acquire(&root, &volume, &other)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(fs::read_dir(&uses).unwrap().count(), 2);
    }
}

#[cfg(not(unix))]
mod imp {
    use std::{io, path::Path};
    pub(super) struct Use;
    impl Use {
        pub(super) fn acquire(
            _: &Path,
            _: &str,
            _: bool,
            _: Option<&mut dyn FnMut() -> io::Result<bool>>,
        ) -> io::Result<(Self, usize)> {
            Err(io::Error::other("private home leases require Unix"))
        }
        pub(super) fn finish(self) -> io::Result<()> {
            Err(io::Error::other("private home leases require Unix"))
        }
    }
}
