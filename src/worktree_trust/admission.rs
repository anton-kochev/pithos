//! Host-wide durable bind intents under the same lock as repository approval.
//!
//! An intent precedes any mount-bearing Docker spawn. Dropping its local owner
//! does not settle an outstanding attachment. Actual launcher admission and
//! exact original-engine settlement are separate from this storage contract.

mod local_broker;
mod local_stage;
#[cfg(test)]
pub(crate) use local_broker::BrokerControlOwner;
use local_broker::BrokerControlRecord;
use local_stage::LocalControlRecord;
pub(crate) use local_stage::LocalStageOwner;
#[cfg(test)]
pub(crate) use local_stage::before_fixture_stage_mkdir;

use super::mounts::HostBind;
use super::{
    Anchor, GrantRecord, Identity, Store, check_directory, disjoint, hex, mkdir_at, owned_child,
    path_text, read_record_bounded, refused,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

const MAX_USE_BYTES: usize = 128 * 1024;
const MAX_BINDS: usize = 32;
const MAX_CONTROLS: usize = 64;
const MAX_DEPTH: usize = 128;
const PREPARED: &[u8] = b"prepared-v1\n";
const CREATING: &[u8] = b"creating-v1\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BindSnapshot {
    bind: HostBind,
    directory: bool,
    // Source itself, followed by its naming ancestors in host order.
    identities: Vec<Identity>,
}

fn identity_chain(path: &Path) -> io::Result<Vec<Identity>> {
    let mut identities = Vec::new();
    for part in path.ancestors() {
        if identities.len() == MAX_DEPTH {
            return Err(refused("host bind path is too deep"));
        }
        let meta = fs::symlink_metadata(part)?;
        if meta.file_type().is_symlink() {
            return Err(refused("host bind name is not canonical"));
        }
        identities.push(Identity::from_metadata(&meta)?);
    }
    Ok(identities)
}

impl BindSnapshot {
    fn capture(bind: &HostBind) -> io::Result<Self> {
        path_text(&bind.source)?;
        path_text(&bind.destination)?;
        if fs::canonicalize(&bind.source)? != bind.source {
            return Err(refused("host bind source is not canonical"));
        }
        let directory = fs::symlink_metadata(&bind.source)?.is_dir();
        let identities = identity_chain(&bind.source)?;
        Ok(Self {
            bind: bind.clone(),
            directory,
            identities,
        })
    }

    fn valid(&self) -> io::Result<()> {
        path_text(&self.bind.source)?;
        path_text(&self.bind.destination)?;
        if self.identities.len() != self.bind.source.ancestors().count()
            || self.identities.is_empty()
            || self.identities.len() > MAX_DEPTH
            || self.identities.iter().any(|id| !id.valid())
        {
            return Err(refused("invalid outstanding host bind identity"));
        }
        Ok(())
    }
}

/// Immutable host control naming route. A missing suffix is anchored to the
/// deepest existing prefix, not treated as ownership of that whole directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlRoute {
    path: PathBuf,
    missing: usize,
    identities: Vec<Identity>,
}
impl ControlRoute {
    fn capture(path: &Path, prefix: &Path, missing: usize) -> io::Result<Self> {
        path_text(path)?;
        let mut identities = Vec::new();
        for part in prefix.ancestors() {
            if identities.len() == MAX_DEPTH {
                return Err(refused("host control path is too deep"));
            }
            identities.push(Identity::from_metadata(&fs::symlink_metadata(part)?)?);
        }
        let route = Self {
            path: path.to_owned(),
            missing,
            identities,
        };
        route.valid()?;
        Ok(route)
    }
    fn valid(&self) -> io::Result<()> {
        path_text(&self.path)?;
        if self.identities.is_empty()
            || self.path.ancestors().count() > MAX_DEPTH
            || self.identities.len().checked_add(self.missing)
                != Some(self.path.ancestors().count())
            || self.identities.iter().any(|id| !id.valid())
        {
            return Err(refused("invalid host control identity"));
        }
        Ok(())
    }
    fn suffix(&self) -> io::Result<&Path> {
        let prefix = self
            .path
            .ancestors()
            .nth(self.missing)
            .ok_or_else(|| refused("invalid host control prefix"))?;
        self.path.strip_prefix(prefix).map_err(io::Error::other)
    }
    fn overlaps_named(&self, writable: &BindSnapshot) -> bool {
        self.path.starts_with(&writable.bind.source)
            || writable.bind.source.starts_with(&self.path)
            || (self.missing == 0 && writable.identities.contains(&self.identities[0]))
            || (writable.directory && self.identities.contains(&writable.identities[0]))
    }
    fn overlaps(&self, writable: &BindSnapshot) -> bool {
        if self.overlaps_named(writable) {
            return true;
        }
        if self.missing == 0 {
            return false;
        }
        let Ok(suffix) = self.suffix() else {
            return true;
        };
        // A saved absent suffix may have materialized below the same parent
        // inode after that parent was renamed. Compare relative locations,
        // not the old absolute names or arbitrary shared ancestor identities.
        for (ancestor, identity) in writable.bind.source.ancestors().zip(&writable.identities) {
            if identity != &self.identities[0] {
                continue;
            }
            let Ok(relative) = writable.bind.source.strip_prefix(ancestor) else {
                return true;
            };
            if relative.starts_with(suffix) || suffix.starts_with(relative) {
                return true;
            }
            // If the saved anchor is still observable here, compare actual
            // identities too (including filesystem-specific path aliases).
            // Never discard historical evidence when old names have moved.
            if fs::symlink_metadata(ancestor)
                .and_then(|m| Identity::from_metadata(&m))
                .is_ok_and(|id| &id == identity)
            {
                match ControlSnapshot::capture(&ancestor.join(suffix)) {
                    Ok(current)
                        if current.named.overlaps_named(writable)
                            || current.resolved.overlaps_named(writable) =>
                    {
                        return true;
                    }
                    Ok(_) => {}
                    Err(_) => return true,
                }
            }
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlSnapshot {
    named: ControlRoute,
    resolved: ControlRoute,
}
impl ControlSnapshot {
    fn capture(path: &Path) -> io::Result<Self> {
        path_text(path)?;
        let mut prefix = path;
        let mut missing = 0;
        loop {
            match fs::symlink_metadata(prefix) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    prefix = prefix
                        .parent()
                        .ok_or_else(|| refused("host control parent unavailable"))?;
                    missing += 1;
                    if missing >= MAX_DEPTH {
                        return Err(refused("host control path is too deep"));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        // Canonicalizing the existing prefix also rejects dangling aliases.
        let resolved_prefix = prefix.canonicalize()?;
        if missing != 0 && !fs::metadata(&resolved_prefix)?.is_dir() {
            return Err(refused("host control parent is not a directory"));
        }
        let resolved = if missing == 0 {
            resolved_prefix.clone()
        } else {
            resolved_prefix.join(path.strip_prefix(prefix).map_err(io::Error::other)?)
        };
        let snapshot = Self {
            named: ControlRoute::capture(path, prefix, missing)?,
            resolved: ControlRoute::capture(&resolved, &resolved_prefix, missing)?,
        };
        snapshot.valid()?;
        Ok(snapshot)
    }
    fn valid(&self) -> io::Result<()> {
        self.named.valid()?;
        self.resolved.valid()?;
        if self.named.missing != self.resolved.missing
            || self.named.suffix()? != self.resolved.suffix()?
        {
            return Err(refused("inconsistent host control route"));
        }
        Ok(())
    }
    fn overlaps(&self, bind: &BindSnapshot) -> bool {
        bind.bind.writable && (self.named.overlaps(bind) || self.resolved.overlaps(bind))
    }
}

#[cfg(test)]
#[test]
fn control_projection_requires_the_same_missing_suffix_in_both_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut snapshot = ControlSnapshot::capture(&root.join("absent/config")).unwrap();
    snapshot.valid().unwrap();
    snapshot.resolved.path.set_file_name("different");
    assert!(snapshot.valid().is_err());
}

/// Host-captured Docker selection and daemon identity. A missing origin may
/// retain an ordinary intent, but cannot authorize its removal by observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineOrigin {
    selection: String,
    daemon: String,
}

impl EngineOrigin {
    pub fn new(selection: [u8; 32], daemon: String) -> io::Result<Self> {
        Self::from_digest(hex(&selection), daemon)
    }

    /// A frozen selection may already expose its canonical SHA-256 digest.
    pub fn from_digest(selection: String, daemon: String) -> io::Result<Self> {
        let origin = Self { selection, daemon };
        origin.validate()?;
        Ok(origin)
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if !full_hex_id(self.selection.as_bytes())
            || self.daemon.is_empty()
            || self.daemon.len() > 256
            || !self
                .daemon
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
        {
            return Err(refused("invalid original engine identity"));
        }
        Ok(())
    }
}

fn full_hex_id(bytes: &[u8]) -> bool {
    bytes.len() == 64
        && bytes
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UseRecord {
    version: u8,
    claim: String,
    origin: Option<EngineOrigin>,
    binds: Vec<BindSnapshot>,
    controls: Vec<ControlSnapshot>,
    #[serde(default, skip_serializing_if = "is_false")]
    zero_host_binds: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned_primary: Option<GrantRecord>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl UseRecord {
    fn capture(
        claim: String,
        origin: Option<EngineOrigin>,
        binds: &[HostBind],
        pinned_primary: Option<GrantRecord>,
        allow_empty: bool,
        controls: &[PathBuf],
    ) -> io::Result<Self> {
        if (binds.is_empty() && !allow_empty) || binds.len() > MAX_BINDS {
            return Err(refused("expected a bounded complete host mount inventory"));
        }
        let names: BTreeSet<_> = controls.iter().collect();
        if names.len() > MAX_CONTROLS {
            return Err(refused("too many host control paths"));
        }
        let record = Self {
            version: 2,
            claim,
            origin,
            binds: binds
                .iter()
                .map(BindSnapshot::capture)
                .collect::<io::Result<_>>()?,
            controls: names
                .into_iter()
                .map(|path| ControlSnapshot::capture(path))
                .collect::<io::Result<_>>()?,
            zero_host_binds: binds.is_empty(),
            pinned_primary,
        };
        record.validate(&record.claim)?;
        record.protect_controls(&record)?;
        record.verify_current()?;
        Ok(record)
    }

    fn validate(&self, name: &str) -> io::Result<()> {
        if self.version != 2
            || self.controls.len() > MAX_CONTROLS
            || self.claim != name
            || self.binds.is_empty() != self.zero_host_binds
            || (self.zero_host_binds && (self.origin.is_none() || self.pinned_primary.is_some()))
            || self.binds.len() > MAX_BINDS
        {
            return Err(refused("invalid outstanding host mount intent"));
        }
        if !full_hex_id(self.claim.as_bytes()) {
            return Err(refused("invalid mount claim identity"));
        }
        if let Some(origin) = &self.origin {
            origin.validate()?;
        }
        let mut targets = BTreeSet::new();
        for source in &self.binds {
            source.valid()?;
            if !targets.insert(&source.bind.destination) {
                return Err(refused("duplicate host bind destination"));
            }
        }
        let mut controls = BTreeSet::new();
        for control in &self.controls {
            control.valid()?;
            if !controls.insert(&control.named.path) {
                return Err(refused("duplicate host control path"));
            }
        }
        if let Some(pin) = &self.pinned_primary {
            let primary = Path::new(&pin.primary);
            if pin.version != super::ACTIVE_VERSION
                || pin.permission != super::PERMISSION
                || !pin.root_id.valid()
                || !pin.git_id.valid()
                || self.origin.is_none()
            {
                return Err(refused("invalid trusted mount intent"));
            }
            path_text(primary)?;
            if !self.has_exact_pin(&primary.join(".git"), &pin.git_id) {
                return Err(refused("trusted mount intent lacks the exact Git bind"));
            }
        }
        Ok(())
    }

    fn has_exact_pin(&self, common: &Path, identity: &Identity) -> bool {
        self.binds.iter().any(|saved| {
            saved.directory
                && saved.bind.writable
                && saved.bind.source == common
                && saved.bind.destination == common
                && &saved.identities[0] == identity
        })
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_USE_BYTES {
            return Err(refused("mount intent record too large"));
        }
        Ok(bytes)
    }

    fn load(store: &Store, name: &str) -> io::Result<Self> {
        let bytes = read_record_bounded(&store.dir, name, true, MAX_USE_BYTES)?;
        Self::decode(&bytes, name)
    }

    fn decode(bytes: &[u8], name: &str) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        record.validate(name)?;
        if record.encode()? != bytes {
            return Err(refused("noncanonical host mount intent"));
        }
        Ok(record)
    }

    fn verify_current(&self) -> io::Result<()> {
        for saved in &self.binds {
            if BindSnapshot::capture(&saved.bind)? != *saved {
                return Err(refused("host bind identity changed before admission"));
            }
        }
        for saved in &self.controls {
            if ControlSnapshot::capture(&saved.named.path)? != *saved {
                return Err(refused("host control identity changed before admission"));
            }
        }
        Ok(())
    }

    fn protect_controls(&self, writer: &Self) -> io::Result<()> {
        protect_control_paths(self.controls.iter(), &writer.binds)
    }

    fn preserves(&self, anchor: &Anchor) -> io::Result<()> {
        // Even a moved or detached consumer remains represented by the identities
        // saved before launch. A stale name alone cannot prove disjointness.
        let primary_chain = identity_chain(&anchor.primary)?;
        self.preserves_location(&anchor.record, &primary_chain)
    }

    fn permits_shared_git(&self, protected: &GrantRecord) -> io::Result<()> {
        let common = Path::new(&protected.primary).join(".git");
        for saved in &self.binds {
            if saved.bind.writable
                && (saved.bind.source == common || saved.identities[0] == protected.git_id)
            {
                let approved = self.pinned_primary.as_ref().is_some_and(|pin| {
                    pin.primary == protected.primary
                        && pin.root_id == protected.root_id
                        && pin.git_id == protected.git_id
                });
                if !approved
                    || saved.bind.source != common
                    || saved.bind.destination != common
                    || saved.identities[0] != protected.git_id
                {
                    return Err(refused(
                        "only an approved Pi plan can add this shared Git bind",
                    ));
                }
            }
        }
        Ok(())
    }

    fn preserves_outstanding_pin(&self, existing: &Self) -> io::Result<()> {
        let Some(pin) = &existing.pinned_primary else {
            return Ok(());
        };
        let common = Path::new(&pin.primary).join(".git");
        let saved = existing
            .binds
            .iter()
            .find(|bind| {
                bind.bind.source == common
                    && bind.bind.destination == common
                    && bind.identities[0] == pin.git_id
            })
            .ok_or_else(|| refused("outstanding trusted Git bind missing"))?;
        // The original ancestor identities remain relevant even after untrust
        // or a move. Do not require an extant grant to protect a retained bind.
        self.permits_shared_git(pin)?;
        self.preserves_location(pin, &saved.identities[1..])
    }

    fn preserves_location(
        &self,
        protected: &GrantRecord,
        primary_chain: &[Identity],
    ) -> io::Result<()> {
        let primary = Path::new(&protected.primary);
        let common = primary.join(".git");
        for saved in &self.binds {
            if saved.directory
                && saved.bind.writable
                && (primary.starts_with(&saved.bind.source)
                    || primary_chain.contains(&saved.identities[0]))
            {
                // Only an independently admitted exact nested Pi plan can
                // preserve this location while mounting its writable parent.
                let pinned = self.pinned_primary.as_ref().is_some_and(|pin| {
                    pin.primary == protected.primary
                        && pin.root_id == protected.root_id
                        && pin.git_id == protected.git_id
                });
                if pinned
                    && saved.bind.source == primary
                    && saved.bind.destination == primary
                    && saved.identities[0] == protected.root_id
                    && self.has_exact_pin(&common, &protected.git_id)
                {
                    continue;
                }
                return Err(refused(
                    "close outstanding Pi sessions that can change this Git directory's location",
                ));
            }
        }
        Ok(())
    }
}

fn protect_control_paths<'a>(
    mut controls: impl Iterator<Item = &'a ControlSnapshot>,
    binds: &[BindSnapshot],
) -> io::Result<()> {
    if controls.any(|control| binds.iter().any(|bind| control.overlaps(bind))) {
        return Err(refused(
            "writable host bind overlaps an outstanding private host control",
        ));
    }
    Ok(())
}

// The shared registry scans all intent kinds, but only a mount record
// can carry a container receipt or a shared Git pin.
enum OutstandingUse {
    Mount(UseRecord),
    LocalAppStage(LocalControlRecord),
    BrokerControls(BrokerControlRecord),
}

impl OutstandingUse {
    fn load(store: &Store, name: &str) -> io::Result<Self> {
        let bytes = read_record_bounded(&store.dir, name, true, MAX_USE_BYTES)?;
        let header: serde_json::Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        match header.get("version").and_then(serde_json::Value::as_u64) {
            Some(2) => Ok(Self::Mount(UseRecord::decode(&bytes, name)?)),
            Some(3) => Ok(Self::LocalAppStage(LocalControlRecord::decode(
                &bytes, name,
            )?)),
            Some(4) => Ok(Self::BrokerControls(BrokerControlRecord::decode(
                &bytes, name,
            )?)),
            _ => Err(refused("unknown host admission intent version")),
        }
    }
}

pub(super) fn private_child(store: &Store, name: &str, create: bool) -> io::Result<Option<Store>> {
    let dir = match owned_child(&store.dir, name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            mkdir_at(&store.dir, name)?;
            owned_child(&store.dir, name)?
        }
        result => result?,
    };
    check_directory(&dir, true, true)?;
    if create {
        super::sync_directory_entry(&store.dir)?;
    }
    let child = Store {
        path: store.path.join(name),
        dir,
    };
    child.verify()?;
    Ok(Some(child))
}

fn uses(store: &Store, create: bool) -> io::Result<Option<Store>> {
    private_child(store, "uses", create)
}

// Outstanding claims have no global count ceiling: unrelated uncertain
// launches must not permanently consume a slot needed by another workspace.
// Bound each record, and scan it without keeping all records in memory.
fn visit_uses(
    uses: &Store,
    recover: bool,
    mut visit: impl FnMut(OutstandingUse) -> io::Result<()>,
) -> io::Result<()> {
    let mut scratch = None;
    super::visit_directory_names(&uses.dir, |name| {
        if name == "receipts" {
            check_directory(&owned_child(&uses.dir, name)?, true, true)?;
        } else if full_hex_id(name.as_bytes()) {
            visit(OutstandingUse::load(uses, name)?)?;
        } else if name.strip_prefix(".new-").is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) && scratch.is_none()
        {
            uses.validate_scratch(name, MAX_USE_BYTES)?;
            scratch = Some(name.to_owned());
        } else {
            return Err(refused("invalid outstanding mount intent directory entry"));
        }
        Ok(())
    })?;
    if recover {
        if let Some(name) = scratch {
            super::unlink_at(&uses.dir, &name)?;
            uses.sync_updates()?;
        }
    }
    uses.verify()
}

/// Called with the same exclusive store lock that will publish a new grant.
pub(super) fn check_enrollment(store: &Store, anchor: &Anchor) -> io::Result<()> {
    let Some(uses) = uses(store, false)? else {
        return Ok(());
    };
    visit_uses(&uses, false, |record| match record {
        OutstandingUse::Mount(record) => record.preserves(anchor),
        OutstandingUse::LocalAppStage(_) | OutstandingUse::BrokerControls(_) => Ok(()),
    })
}

/// An exclusive, short host transaction. Never hold this across an interactive
/// consent dialog or completed session lifetime. A reserved intent survives it.
pub struct AdmissionTxn {
    protected_root: PathBuf,
    store: Store,
    active: bool,
}

pub struct PiAdmission {
    transaction: AdmissionTxn,
    checkout: PathBuf,
    selection: Option<super::MountSelection>,
}

/// Keep permission and overlapping plans fenced through one bounded create
/// and inspection. Release before starting the interactive process.
#[must_use]
pub struct ReservedPi {
    admission: PiAdmission,
    pending: PendingUse,
}

/// Ordinary helper fence, including a complete empty bind projection.
/// The trusted helper must also verify its full volume/configuration plan.
#[must_use]
#[allow(dead_code)]
pub(crate) struct ReservedOrdinary {
    transaction: AdmissionTxn,
    pending: PendingUse,
}
#[allow(dead_code)]
impl ReservedOrdinary {
    pub(crate) fn claim(&self) -> &str {
        self.pending.claim()
    }
    pub(crate) fn matches_origin(&self, origin: &EngineOrigin) -> bool {
        self.pending.record.origin.as_ref() == Some(origin)
    }
    pub(crate) fn begin_create(&mut self) -> io::Result<()> {
        self.transaction.store.verify()?;
        self.pending.begin_create_under(&self.transaction.store)
    }
    pub(crate) fn verify_sources(&self) -> io::Result<()> {
        self.transaction.store.verify()?;
        let uses = uses(&self.transaction.store, false)?
            .ok_or_else(|| refused("outstanding mount intent missing"))?;
        self.pending.verify_marker(&uses)?;
        self.pending.record.verify_current()
    }
    pub(crate) fn record_created(&mut self, id: &str) -> io::Result<()> {
        self.pending
            .record_created_under(&self.transaction.store, id)
    }
    pub(crate) fn retain_for_cleanup(self) -> PendingUse {
        self.pending
    }
    pub(crate) fn complete_creation(
        mut self,
        configured: &[HostBind],
        effective: &[HostBind],
    ) -> io::Result<PendingUse> {
        self.transaction.store.verify()?;
        self.pending.confirm_inventory(configured, effective)?;
        Ok(self.pending)
    }
}

impl ReservedPi {
    /// Save this before any external operation so a failed verification
    /// or interrupted start remains recoverable by the original host owner.
    pub fn claim(&self) -> &str {
        self.pending.claim()
    }

    pub(crate) fn matches_origin(&self, origin: &EngineOrigin) -> bool {
        self.pending.record.origin.as_ref() == Some(origin)
    }

    /// Release admission without allowing a start. The returned claim is
    /// still durable; settle prepared or confirmed-created state explicitly.
    pub fn abandon(self) -> String {
        self.pending.claim().to_owned()
    }

    /// Keep only the local owner of a failed create-publication attempt,
    /// releasing the admission transaction. This is never start authority.
    pub(crate) fn retain_for_cleanup(self) -> PendingUse {
        self.pending
    }

    pub fn begin_create(&mut self) -> io::Result<()> {
        self.admission.verify()?;
        self.pending
            .begin_create_under(&self.admission.transaction.store)
    }
    pub(crate) fn verify_sources(&self) -> io::Result<()> {
        self.admission.verify()?;
        let uses = uses(&self.admission.transaction.store, false)?
            .ok_or_else(|| refused("outstanding mount intent missing"))?;
        self.pending.verify_marker(&uses)?;
        self.pending.record.verify_current()
    }
    pub fn record_created(&mut self, id: &str) -> io::Result<()> {
        self.pending
            .record_created_under(&self.admission.transaction.store, id)
    }
    /// The host Docker owner supplies both configured and resolved bind
    /// inventories from the exact newly created container. No start on error;
    /// recover the retained claim using the identity saved before creation.
    pub fn complete_creation(
        mut self,
        configured: &[HostBind],
        effective: &[HostBind],
    ) -> io::Result<PendingUse> {
        self.admission.verify()?;
        self.pending.confirm_inventory(configured, effective)?;
        Ok(self.pending)
    }
}

impl PiAdmission {
    pub fn common(&self) -> Option<&Path> {
        self.selection.as_ref().map(super::MountSelection::common)
    }

    fn verify(&self) -> io::Result<()> {
        self.transaction.store.verify()?;
        if let Some(selection) = &self.selection {
            selection.verify()?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn reserve(self, binds: &[HostBind], origin: EngineOrigin) -> io::Result<ReservedPi> {
        self.reserve_with_controls(binds, origin, &[])
    }
    pub(crate) fn reserve_with_controls(
        self,
        binds: &[HostBind],
        origin: EngineOrigin,
        controls: &[PathBuf],
    ) -> io::Result<ReservedPi> {
        self.verify()?;
        if !binds.contains(&HostBind::same_path(&self.checkout)) {
            return Err(refused("Pi plan lacks its exact workspace bind"));
        }
        let pinned = match &self.selection {
            Some(selection) => {
                if !binds.contains(&HostBind::same_path(selection.common())) {
                    return Err(refused("Pi plan lacks its approved Git bind"));
                }
                super::mounts::preserves_common_location(selection.common(), binds)?;
                Some(selection.anchors[selection.index].record.clone())
            }
            None => None,
        };
        let pending =
            self.transaction
                .reserve_under(binds, Some(origin), pinned, false, controls)?;
        Ok(ReservedPi {
            admission: self,
            pending,
        })
    }
}

impl AdmissionTxn {
    /// Select only from the active registry. The transaction remains owned
    /// until the caller either reserves the plan or abandons admission.
    pub fn select_pi(self, checkout: &Path) -> io::Result<PiAdmission> {
        if !self.active {
            return Err(refused("Pi admission requires the active registry"));
        }
        let selection = super::select_mount(
            &self.store,
            &self.protected_root,
            checkout,
            super::ACTIVE_VERSION,
        )?;
        Ok(PiAdmission {
            transaction: self,
            checkout: checkout.to_owned(),
            selection,
        })
    }

    /// An ordinary/raw workspace takes the same create/inspection transaction
    /// but can never select an approved shared Git mount. The caller decides
    /// from the host launch target, not the container's command text.
    pub(crate) fn select_ordinary_workspace(self, checkout: &Path) -> io::Result<PiAdmission> {
        if !self.active {
            return Err(refused("workspace admission requires the active registry"));
        }
        Ok(PiAdmission {
            transaction: self,
            checkout: checkout.to_owned(),
            selection: None,
        })
    }

    /// Open only the account-wide, explicitly active namespace. The caller
    /// retains the transition gate through admission and launch ownership.
    pub fn open_active(gate: &super::transition::TransitionGate) -> io::Result<Self> {
        let (store, protected_root) = gate.active_registry()?;
        Self::lock_store(store, protected_root, true)
    }

    #[cfg(test)]
    pub(super) fn open(home: &Path) -> io::Result<Self> {
        let store =
            Store::open(home, true)?.ok_or_else(|| refused("host admission state unavailable"))?;
        let root = store.path.clone();
        Self::lock_store(store, root, false)
    }

    fn open_existing(path: &Path) -> io::Result<Self> {
        let dir = super::trusted_directory(path, true)?;
        Self::lock_store(
            Store {
                path: path.to_owned(),
                dir,
            },
            path.to_owned(),
            false,
        )
    }

    fn lock_store(store: Store, protected_root: PathBuf, active: bool) -> io::Result<Self> {
        FileExt::try_lock_exclusive(&store.dir)?;
        store.verify()?;
        Ok(Self {
            protected_root,
            store,
            active,
        })
    }

    /// A released PREPARED intent cannot have created a container. Reclaim
    /// its overlap reservation, but keep its positive receipt for a managed
    /// manifest that may have been durably published before the owner died.
    pub(crate) fn recover_released_prepared(&self) -> io::Result<()> {
        let Some(uses) = uses(&self.store, false)? else {
            return Ok(());
        };
        let Some(receipts) = private_child(&uses, "receipts", false)? else {
            // The parent may have been durably created immediately before
            // interruption. Only a verified empty directory is recoverable
            // without receipts; an existing intent always retains its debt.
            super::visit_directory_names(&uses.dir, |_| {
                Err(refused("mount intent has no receipt directory"))
            })?;
            return uses.verify();
        };
        visit_uses(&uses, true, |record| {
            // The local stage protocol has independent cleanup evidence.
            // Never recover it through a container's PREPARED receipt.
            let OutstandingUse::Mount(record) = record else {
                return Ok(());
            };
            let _owner = match OwnerLease::acquire(&uses, &record) {
                Ok(owner) => owner,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            };
            match read_record_bounded(&receipts.dir, &record.claim, true, 64) {
                Ok(state) if state == PREPARED => {}
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
            sync_receipt(&receipts, &record.claim)?;
            super::unlink_at(&uses.dir, &record.claim)?;
            uses.sync_updates()
        })
    }

    /// Recover an abandoned reservation only with positive protocol evidence
    /// that its owner never began creation. Missing state is not that evidence.
    pub fn settle_prepared_claim(self, claim: &str) -> Result<SettlementOutcome, SettlementError> {
        self.settle_unstarted_claim(claim, false, None)
    }

    /// Observe positive prepared state under this transaction before the
    /// caller durably records that its managed resource never spawned.
    pub(crate) fn prove_prepared_for(
        &self,
        claim: &str,
        origin: Option<&EngineOrigin>,
    ) -> io::Result<()> {
        if !full_hex_id(claim.as_bytes()) {
            return Err(refused("invalid mount claim identity"));
        }
        let uses =
            uses(&self.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        let _owner = match UseRecord::load(&uses, claim) {
            Ok(record) => {
                if origin.is_some_and(|origin| record.origin.as_ref() != Some(origin)) {
                    return Err(refused("prepared mount origin changed"));
                }
                Some(OwnerLease::acquire(&uses, &record)?)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        if read_record_bounded(&receipts.dir, claim, true, 64)? != PREPARED {
            return Err(refused("mount creation may have begun"));
        }
        sync_receipt(&receipts, claim)?;
        uses.sync_updates()
    }

    /// Only a host owner with independent durable positive no-exec evidence
    /// may settle CREATING or retry a previously removed intent this way.
    #[cfg(test)]
    pub(crate) fn settle_no_spawn_claim(
        self,
        claim: &str,
    ) -> Result<SettlementOutcome, SettlementError> {
        self.settle_unstarted_claim(claim, true, None)
    }

    pub(crate) fn settle_no_spawn_claim_for(
        self,
        claim: &str,
        origin: &EngineOrigin,
    ) -> Result<SettlementOutcome, SettlementError> {
        self.settle_unstarted_claim(claim, true, Some(origin))
    }

    fn settle_unstarted_claim(
        self,
        claim: &str,
        confirmed_no_exec: bool,
        origin: Option<&EngineOrigin>,
    ) -> Result<SettlementOutcome, SettlementError> {
        if !full_hex_id(claim.as_bytes()) {
            return Err(refused("invalid mount claim identity").into());
        }
        let uses =
            uses(&self.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        let owner = match UseRecord::load(&uses, claim) {
            Ok(record) => {
                if origin.is_some_and(|origin| record.origin.as_ref() != Some(origin)) {
                    return Err(refused("no-spawn mount origin changed").into());
                }
                Some(OwnerLease::acquire(&uses, &record)?)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && confirmed_no_exec => None,
            Err(error) => return Err(error.into()),
        };
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        let receipt = match read_record_bounded(&receipts.dir, claim, true, 64) {
            Ok(state) if state == PREPARED || (confirmed_no_exec && state == CREATING) => true,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && owner.is_none()
                    && confirmed_no_exec =>
            {
                false
            }
            _ => {
                return Err(refused(
                    "mount creation may have begun or receipt contradicts no-spawn evidence",
                )
                .into());
            }
        };
        if owner.is_some() {
            super::unlink_at(&uses.dir, claim)?;
        }
        uses.sync_updates()
            .map_err(SettlementError::DeletionUncertain)?;
        Ok(if receipt {
            cleanup_receipt(&receipts, claim)
        } else {
            SettlementOutcome::Settled
        })
    }

    /// Confirm the durability of an already absent claim after the caller
    /// has independently proved removal of its known container. Absence here
    /// alone is never evidence that a create or container has gone away.
    pub(crate) fn confirm_settled_claim(
        self,
        claim: &str,
        expected_id: &str,
    ) -> io::Result<SettlementOutcome> {
        if !full_hex_id(claim.as_bytes()) || !full_hex_id(expected_id.as_bytes()) {
            return Err(refused("invalid settled mount identity"));
        }
        let uses = uses(&self.store, false)?
            .ok_or_else(|| refused("mount intent directory unavailable"))?;
        match super::stat_at(&uses.dir, claim) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(refused("mount intent still outstanding")),
        }
        uses.sync_updates()?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        match read_record_bounded(&receipts.dir, claim, true, 64) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SettlementOutcome::Settled),
            Ok(id) if id == expected_id.as_bytes() => Ok(cleanup_receipt(&receipts, claim)),
            // An exact matching receipt whose unlink fails is maintenance
            // debt. Contradictory or unreadable evidence is not equivalent.
            Ok(_) => Err(refused(
                "remaining mount receipt disagrees with removed container",
            )),
            Err(error) => Err(error),
        }
    }

    /// Reopen a released claim only when a host owner durably recorded the
    /// ID of its one completed create operation. No receipt is not proof of
    /// no spawn. The returned owner may observe absence, never start a run.
    pub fn recover_claim(self, claim: &str, observed: &EngineOrigin) -> io::Result<PendingUse> {
        if !full_hex_id(claim.as_bytes()) {
            return Err(refused("invalid mount claim identity"));
        }
        let uses =
            uses(&self.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        let record = UseRecord::load(&uses, claim)?;
        if record.origin.as_ref() != Some(observed) {
            return Err(refused("original Docker selection not confirmed"));
        }
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        let cid = read_record_bounded(&receipts.dir, claim, true, 64)?;
        if !full_hex_id(&cid) {
            return Err(refused("confirmed created container ID unavailable"));
        }
        let owner = OwnerLease::acquire(&uses, &record)?;
        sync_receipt(&receipts, claim)?;
        Ok(PendingUse {
            store_path: self.store.path.clone(),
            record,
            owner,
            recovered: true,
            creation_verified: false,
            beginning: false,
            creating: true,
            created_id: Some(String::from_utf8(cid).map_err(io::Error::other)?),
            marker_unlinked: false,
            settled: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn reserve_helper(
        self,
        binds: &[HostBind],
        origin: EngineOrigin,
    ) -> io::Result<ReservedOrdinary> {
        self.reserve_helper_with_controls(binds, origin, &[])
    }
    #[allow(dead_code)]
    pub(crate) fn reserve_helper_with_controls(
        self,
        binds: &[HostBind],
        origin: EngineOrigin,
        controls: &[PathBuf],
    ) -> io::Result<ReservedOrdinary> {
        if !self.active {
            return Err(refused("helper admission requires the active registry"));
        }
        let pending = self.reserve_under(binds, Some(origin), None, true, controls)?;
        Ok(ReservedOrdinary {
            transaction: self,
            pending,
        })
    }

    /// Reserve the complete ordinary host mount inventory before any Docker
    /// process can create a container. This does not authorize a Git mount.
    #[cfg(test)]
    pub fn reserve_ordinary(self, binds: &[HostBind]) -> io::Result<PendingUse> {
        self.reserve_with_origin(binds, None)
    }

    #[cfg(test)]
    pub fn reserve_with_origin(
        self,
        binds: &[HostBind],
        origin: Option<EngineOrigin>,
    ) -> io::Result<PendingUse> {
        self.reserve_under(binds, origin, None, false, &[])
    }

    fn reserve_under(
        &self,
        binds: &[HostBind],
        origin: Option<EngineOrigin>,
        pinned_primary: Option<GrantRecord>,
        allow_empty: bool,
        controls: &[PathBuf],
    ) -> io::Result<PendingUse> {
        if self.active && origin.is_none() {
            return Err(refused(
                "active mount admission requires the original Docker engine",
            ));
        }
        let (uses, receipts, claim) = self.reserve_names()?;
        let record =
            UseRecord::capture(claim, origin, binds, pinned_primary, allow_empty, controls)?;
        self.check_reservation(&uses, Some(&record), None, &record.controls)?;
        let contents = record.encode()?;
        record.verify_current()?;
        self.store.verify()?;
        // Publish the positive no-create state first. No owner may issue a
        // create until it durably replaces this state with CREATING. An
        // interrupted reservation can leave an orphan receipt, never a spawn.
        receipts.publish(&record.claim, PREPARED)?;
        uses.publish(&record.claim, &contents)?;
        let owner = OwnerLease::acquire(&uses, &record)?;
        Ok(PendingUse {
            store_path: self.store.path.clone(),
            record,
            owner,
            recovered: false,
            creation_verified: false,
            beginning: false,
            creating: false,
            created_id: None,
            marker_unlinked: false,
            settled: None,
        })
    }

    fn reserve_names(&self) -> io::Result<(Store, Store, String)> {
        let uses =
            uses(&self.store, true)?.ok_or_else(|| refused("host admission state unavailable"))?;
        let receipts = private_child(&uses, "receipts", true)?
            .ok_or_else(|| refused("private admission receipts unavailable"))?;
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let claim = hex(&random);
        for dir in [&uses.dir, &receipts.dir] {
            match super::stat_at(dir, &claim) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
                Ok(_) => return Err(refused("duplicate host admission claim")),
            }
        }
        Ok((uses, receipts, claim))
    }

    fn check_reservation(
        &self,
        uses: &Store,
        mount: Option<&UseRecord>,
        local_root: Option<&ControlSnapshot>,
        controls: &[ControlSnapshot],
    ) -> io::Result<()> {
        for saved in mount.into_iter().flat_map(|mount| &mount.binds) {
            // Private host-generated auxiliary files may be deliberately
            // admitted elsewhere, but the admission/approval tree never is.
            disjoint(&self.protected_root, &saved.bind.source)?;
        }
        // Enrollment and ordinary reservation share this exclusive store lock.
        // The reverse acquisition order cannot introduce an unpinned primary
        // after a permission has been recorded.
        let mut anchors = Vec::new();
        for name in self.store.names()? {
            let bytes = super::read_record(&self.store.dir, &name, true)?;
            let version = if self.active {
                super::ACTIVE_VERSION
            } else {
                super::VERSION
            };
            let grant = GrantRecord::decode_version(&bytes, &name, version)?;
            let anchor = Anchor::open(Path::new(&grant.primary), Some(&grant))?;
            if let Some(record) = mount {
                if self.active {
                    record.permits_shared_git(&grant)?;
                }
                record.preserves(&anchor)?;
            }
            anchors.push(anchor);
        }
        visit_uses(uses, true, |existing| match existing {
            OutstandingUse::Mount(existing) => {
                for anchor in &anchors {
                    existing.preserves(anchor)?;
                }
                protect_control_paths(local_root.into_iter().chain(controls), &existing.binds)?;
                if let Some(record) = mount {
                    existing.protect_controls(record)?;
                    record.preserves_outstanding_pin(&existing)?;
                }
                Ok(())
            }
            OutstandingUse::LocalAppStage(existing) => {
                if let Some(record) = mount {
                    protect_control_paths(existing.controls(), &record.binds)?;
                }
                Ok(())
            }
            OutstandingUse::BrokerControls(existing) => {
                if let Some(record) = mount {
                    protect_control_paths(existing.controls(), &record.binds)?;
                }
                Ok(())
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementOutcome {
    Settled,
    ReceiptCleanupPending,
}

#[derive(Debug, thiserror::Error)]
pub enum SettlementError {
    #[error("mount intent retained: {0}")]
    NotConfirmed(#[from] io::Error),
    #[error("mount intent deletion durability uncertain: {0}")]
    DeletionUncertain(io::Error),
}

fn sync_receipt(receipts: &Store, claim: &str) -> io::Result<()> {
    super::open_at(
        &receipts.dir,
        claim,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?
    .sync_all()?;
    receipts.sync_updates()
}

fn cleanup_receipt(receipts: &Store, claim: &str) -> SettlementOutcome {
    if super::unlink_at(&receipts.dir, claim)
        .and_then(|_| receipts.sync_updates())
        .is_ok()
    {
        SettlementOutcome::Settled
    } else {
        SettlementOutcome::ReceiptCleanupPending
    }
}

// The durable intent inode is also the local owner lease. The store lock
// serializes publication/reopening, but is not held throughout a launch.
struct OwnerLease(File);

impl OwnerLease {
    fn acquire(uses: &Store, record: &UseRecord) -> io::Result<Self> {
        let owner = Self::lock(uses, &record.claim)?;
        owner.verify(uses, record)?;
        Ok(owner)
    }

    fn lock(uses: &Store, claim: &str) -> io::Result<Self> {
        let file = Self::open(uses, claim)?;
        FileExt::try_lock_exclusive(&file)?;
        Ok(Self(file))
    }

    fn open(uses: &Store, claim: &str) -> io::Result<File> {
        super::open_at(
            &uses.dir,
            claim,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
    }

    fn verify(&self, uses: &Store, record: &UseRecord) -> io::Result<()> {
        if UseRecord::load(uses, &record.claim)? != *record
            || !super::same_file(&self.0, &Self::open(uses, &record.claim)?)?
        {
            return Err(refused("outstanding mount owner identity changed"));
        }
        Ok(())
    }
}

impl Drop for OwnerLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// Durable outstanding intent. Local Drop is deliberately not a settlement.
#[must_use = "retain the intent until positive launcher settlement"]
pub struct PendingUse {
    store_path: PathBuf,
    record: UseRecord,
    owner: OwnerLease,
    recovered: bool,
    creation_verified: bool,
    beginning: bool,
    creating: bool,
    created_id: Option<String>,
    marker_unlinked: bool,
    settled: Option<SettlementOutcome>,
}

impl PendingUse {
    pub fn claim(&self) -> &str {
        &self.record.claim
    }

    fn confirm_inventory(
        &mut self,
        configured: &[HostBind],
        effective: &[HostBind],
    ) -> io::Result<()> {
        if self.created_id.is_none() {
            return Err(refused("container creation not confirmed"));
        }
        let expected = &self.record.binds;
        let exact = |observed: &[HostBind]| {
            observed.len() == expected.len()
                && expected.iter().all(|saved| observed.contains(&saved.bind))
        };
        if !exact(configured) || !exact(effective) {
            return Err(refused(
                "created container bind inventory differs from admitted plan",
            ));
        }
        self.record.verify_current()?;
        self.creation_verified = true;
        Ok(())
    }

    pub(crate) fn matches_created_id(&self, id: &str) -> bool {
        !self.recovered && self.creation_verified && self.created_id.as_deref() == Some(id)
    }

    /// Match the independently recorded member ID even after an uncertain
    /// settlement barrier. This compares retained identity, not fresh absence.
    pub(crate) fn matches_settlement_id(
        &self,
        claim: &str,
        origin: &EngineOrigin,
        id: &str,
    ) -> bool {
        self.record.claim == claim
            && self.record.origin.as_ref() == Some(origin)
            && self.created_id.as_deref() == Some(id)
    }

    pub(crate) fn matches_recovered(
        &self,
        claim: &str,
        origin: &EngineOrigin,
        store: &Path,
    ) -> bool {
        self.recovered
            && self.record.claim == claim
            && self.record.origin.as_ref() == Some(origin)
            && self.store_path == store
            && self.created_id.is_some()
    }
    pub(crate) fn recovered_id(&self) -> Option<&str> {
        if self.recovered {
            self.created_id.as_deref()
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(super) fn receipt_path(&self) -> PathBuf {
        self.store_path
            .join("uses/receipts")
            .join(&self.record.claim)
    }

    /// A successful return authorizes one create attempt by this host owner.
    /// An interruption after this transition retains the claim until positive
    /// creation/removal evidence (or a confirmed pre-exec failure) is available.
    pub fn begin_create(&mut self) -> io::Result<()> {
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        self.begin_create_under(&txn.store)
    }

    fn begin_create_under(&mut self, store: &Store) -> io::Result<()> {
        if self.recovered
            || self.creating
            || self.marker_unlinked
            || self.settled.is_some()
            || self.record.origin.is_none()
        {
            return Err(refused("mount creation is not available"));
        }
        let uses =
            uses(store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        self.verify_marker(&uses)?;
        self.record.verify_current()?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        let previous = read_record_bounded(&receipts.dir, &self.record.claim, true, 64)?;
        if previous == PREPARED {
            self.beginning = true;
            receipts.replace_state(&self.record.claim, CREATING)?;
        } else if previous == CREATING && self.beginning {
            // The live owner previously attempted the barrier but received
            // no authorization to spawn. Retry durability, not creation.
            sync_receipt(&receipts, &self.record.claim)?;
        } else {
            return Err(refused("mount creation already began or is uncertain"));
        }
        self.beginning = false;
        self.creating = true;
        Ok(())
    }

    /// Record the full ID returned by a positively confirmed, single Docker
    /// create. The trusted launch owner calls this before any start request.
    /// Never use output from an ambiguous lookup or a missing receipt.
    pub fn record_created(&mut self, id: &str) -> io::Result<()> {
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        self.record_created_under(&txn.store, id)
    }

    fn record_created_under(&mut self, store: &Store, id: &str) -> io::Result<()> {
        if self.recovered
            || !self.creating
            || self.marker_unlinked
            || self.settled.is_some()
            || self.record.origin.is_none()
            || self.created_id.as_ref().is_some_and(|saved| saved != id)
            || !full_hex_id(id.as_bytes())
        {
            return Err(refused("invalid confirmed mount creation"));
        }
        let uses =
            uses(store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        self.verify_marker(&uses)?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        match read_record_bounded(&receipts.dir, &self.record.claim, true, 64) {
            Ok(existing) if existing == id.as_bytes() => {
                sync_receipt(&receipts, &self.record.claim)
            }
            Ok(existing) if existing == CREATING => {
                receipts.replace_state(&self.record.claim, id.as_bytes())
            }
            Ok(_) => Err(refused("confirmed mount creation ID changed")),
            Err(error) => Err(error),
        }?;
        self.created_id = Some(id.to_owned());
        Ok(())
    }

    /// Before a destructive exact-ID cleanup attempt, re-establish the
    /// durable intent and receipt even when retaining an earlier owner.
    /// Unlike start verification this does not require current bind names.
    pub(crate) fn verify_removal_receipt(
        &self,
        claim: &str,
        origin: &EngineOrigin,
        id: &str,
    ) -> io::Result<()> {
        self.verify_created_receipt(claim, origin, id, false)
    }

    /// A still-live detached service needs both the acknowledged create
    /// receipt and its original admission/source proof in one transaction.
    pub(crate) fn verify_live_receipt(
        &self,
        claim: &str,
        origin: &EngineOrigin,
        id: &str,
    ) -> io::Result<()> {
        self.verify_created_receipt(claim, origin, id, true)
    }
    fn verify_created_receipt(
        &self,
        claim: &str,
        origin: &EngineOrigin,
        id: &str,
        live: bool,
    ) -> io::Result<()> {
        if self.record.claim != claim
            || self.record.origin.as_ref() != Some(origin)
            || self.created_id.as_deref() != Some(id)
            || (live && !self.matches_created_id(id))
            || self.marker_unlinked
            || self.settled.is_some()
        {
            return Err(refused("exact mount creation receipt not confirmed"));
        }
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        let uses =
            uses(&txn.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        self.owner.verify(&uses, &self.record)?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        if read_record_bounded(&receipts.dir, claim, true, 64)? != id.as_bytes() {
            return Err(refused("confirmed Docker container ID receipt changed"));
        }
        sync_receipt(&receipts, claim)?;
        if live {
            self.record.verify_current()?;
        }
        Ok(())
    }

    pub fn verify_sources(&self) -> io::Result<()> {
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        let uses =
            uses(&txn.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        if self.recovered || self.marker_unlinked || self.settled.is_some() {
            return Err(refused("mount owner cannot start a run"));
        }
        self.owner.verify(&uses, &self.record)?;
        self.record.verify_current()
    }

    /// Settle a positively closed launch after observing its private full-ID
    /// receipt absent on the unchanged, original host Docker selection. The
    /// owning launcher must establish local closure and supply bounded queries
    /// on that selection; neither container input nor an ambient name lookup
    /// can supply this evidence. The owner can retry observations or an
    /// uncertain directory sync; a receipt cleanup problem does not undo a
    /// durably settled intent.
    pub fn settle_closed(
        &mut self,
        observed: &EngineOrigin,
        query: impl FnMut(&[&str]) -> io::Result<Vec<u8>>,
    ) -> Result<SettlementOutcome, SettlementError> {
        let result = self.settle_closed_inner(observed, query);
        match result {
            Err(SettlementError::NotConfirmed(error)) if self.marker_unlinked => {
                Err(SettlementError::DeletionUncertain(error))
            }
            other => other,
        }
    }

    fn settle_closed_inner(
        &mut self,
        observed: &EngineOrigin,
        mut query: impl FnMut(&[&str]) -> io::Result<Vec<u8>>,
    ) -> Result<SettlementOutcome, SettlementError> {
        if let Some(outcome) = self.settled {
            return Ok(outcome);
        }
        if self.record.origin.as_ref() != Some(observed) {
            return Err(refused("original Docker selection not confirmed").into());
        }
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        let uses =
            uses(&txn.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        self.verify_marker(&uses)?;
        let created_id = self
            .created_id
            .as_ref()
            .ok_or_else(|| refused("confirmed mount creation has not been recorded"))?;
        let cid = read_record_bounded(&receipts.dir, &self.record.claim, true, 64)?;
        if cid != created_id.as_bytes() {
            return Err(refused("confirmed Docker container ID receipt changed").into());
        }
        // The intent remains durable during Docker observations. Unrelated
        // launches need not wait for the daemon; revalidate under the same
        // store lock before deleting anything.
        FileExt::unlock(&txn.store.dir)?;
        let id = std::str::from_utf8(&cid).map_err(io::Error::other)?;
        let expected = format!("{}\n", observed.daemon);
        let info = ["info", "--format", "{{.ID}}"];
        if query(&info)? != expected.as_bytes() {
            return Err(refused("original Docker daemon not confirmed").into());
        }
        let filter = format!("id={id}");
        let listing = query(&[
            "container",
            "ls",
            "--all",
            "--no-trunc",
            "--filter",
            &filter,
            "--format",
            "{{.ID}}",
        ])?;
        if query(&info)? != expected.as_bytes() || !listing.is_empty() {
            return Err(refused("exact container removal is not confirmed").into());
        }
        FileExt::try_lock_exclusive(&txn.store.dir)?;
        txn.store.verify()?;
        uses.verify()?;
        receipts.verify()?;
        self.verify_marker(&uses)?;
        if read_record_bounded(&receipts.dir, &self.record.claim, true, 64)? != cid {
            return Err(refused("private mount receipt changed").into());
        }
        // Keep the ID receipt until deletion of the outstanding intent is
        // durable. If the marker reappears after a crash it can still be tied
        // to the same original container.
        if !self.marker_unlinked {
            super::unlink_at(&uses.dir, &self.record.claim)?;
            self.marker_unlinked = true;
        }
        uses.sync_updates()
            .map_err(SettlementError::DeletionUncertain)?;
        let outcome = cleanup_receipt(&receipts, &self.record.claim);
        self.settled = Some(outcome);
        Ok(outcome)
    }

    fn verify_marker(&self, uses: &Store) -> io::Result<()> {
        if self.marker_unlinked {
            match super::stat_at(&uses.dir, &self.record.claim) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
                Ok(_) => Err(refused("removed intent unexpectedly reappeared")),
            }
        } else {
            self.owner.verify(uses, &self.record)
        }
    }

    // Used only by the trusted host owner after a positively established
    // pre-exec failure. Local child exit or a missing receipt isn't proof.
    #[cfg(test)]
    pub(super) fn finish_no_spawn(&mut self) -> Result<SettlementOutcome, SettlementError> {
        let result = self.finish_no_spawn_inner();
        match result {
            Err(error) if self.marker_unlinked => Err(SettlementError::DeletionUncertain(error)),
            Err(error) => Err(SettlementError::NotConfirmed(error)),
            Ok(outcome) => Ok(outcome),
        }
    }

    #[cfg(test)]
    fn finish_no_spawn_inner(&mut self) -> io::Result<SettlementOutcome> {
        if self.recovered {
            return Err(refused("recovery cannot assert no spawn"));
        }
        if let Some(outcome) = self.settled {
            return Ok(outcome);
        }
        let txn = AdmissionTxn::open_existing(&self.store_path)?;
        let uses =
            uses(&txn.store, false)?.ok_or_else(|| refused("outstanding mount intent missing"))?;
        self.verify_marker(&uses)?;
        let receipts = private_child(&uses, "receipts", false)?
            .ok_or_else(|| refused("private mount receipts unavailable"))?;
        let receipt = read_record_bounded(&receipts.dir, &self.record.claim, true, 64)?;
        if receipt != PREPARED && !(self.creating && receipt == CREATING) {
            return Err(refused("local no-spawn conflicts with a container receipt"));
        }
        if !self.marker_unlinked {
            super::unlink_at(&uses.dir, &self.record.claim)?;
            self.marker_unlinked = true;
        }
        uses.sync_updates()?;
        let outcome = cleanup_receipt(&receipts, &self.record.claim);
        self.settled = Some(outcome);
        Ok(outcome)
    }
}
