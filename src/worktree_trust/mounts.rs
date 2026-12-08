//! Compatibility of a host-selected mount inventory with a trusted primary's
//! directory location. This is a check on settled, canonical source names,
//! not Docker discovery or a reservation.

use std::{
    io,
    path::{Path, PathBuf},
};

use super::refused;
use crate::docker::workspace::covers;

/// One actual or proposed host bind. The caller must provide the complete
/// bind inventory for one container, including aliases and auxiliary binds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostBind {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub writable: bool,
}

impl HostBind {
    pub fn same_path(path: &Path) -> Self {
        Self {
            source: path.to_owned(),
            destination: path.to_owned(),
            writable: true,
        }
    }
}

/// Check whether a complete mount layout protects the approved `.git` name.
/// The anchor itself is independently identity-verified by the caller.
pub fn preserves_common_location(common: &Path, binds: &[HostBind]) -> io::Result<()> {
    use std::{collections::BTreeSet, fs};
    let primary = common
        .parent()
        .ok_or_else(|| refused("missing primary path"))?;
    if common.file_name() != Some(std::ffi::OsStr::new(".git"))
        || fs::canonicalize(common)? != common
        || !fs::symlink_metadata(common)?.is_dir()
    {
        return Err(refused("expected a canonical primary Git directory"));
    }
    let mut destinations = BTreeSet::new();
    for bind in binds {
        super::path_text(&bind.destination)?;
        super::path_text(&bind.source)?;
        if fs::canonicalize(&bind.source)? != bind.source || !destinations.insert(&bind.destination)
        {
            return Err(refused("unverified host bind inventory"));
        }
    }
    let direct_pin = binds
        .iter()
        .any(|bind| bind.writable && bind.source == common && bind.destination == common);
    for bind in binds {
        if bind.writable
            && fs::symlink_metadata(&bind.source)?.is_dir()
            && covers(&bind.source, primary)?
        {
            // Only the exact primary same-path view gains the protection of
            // the separate child mount; aliases and ancestor views do not.
            if !(direct_pin && bind.source == primary && bind.destination == primary) {
                return Err(refused(
                    "writable bind can change an approved Git directory's location",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn trusted_primary_and_linked_can_use_the_same_git_location() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let primary = root.join("api");
        let common = primary.join(".git");
        let linked = root.join("api-a");
        fs::create_dir_all(&common).unwrap();
        fs::create_dir(&linked).unwrap();
        let primary_bind = HostBind::same_path(&primary);
        let common_bind = HostBind::same_path(&common);
        let linked_bind = HostBind::same_path(&linked);
        assert!(preserves_common_location(&common, std::slice::from_ref(&primary_bind)).is_err());
        preserves_common_location(&common, &[primary_bind.clone(), common_bind.clone()]).unwrap();
        preserves_common_location(&common, &[linked_bind, common_bind.clone()]).unwrap();
        preserves_common_location(&common, std::slice::from_ref(&common_bind)).unwrap();
        assert!(
            preserves_common_location(&common, &[HostBind::same_path(&root), common_bind.clone()])
                .is_err()
        );
        let another_view = HostBind {
            source: primary,
            destination: PathBuf::from("/other-view"),
            writable: true,
        };
        assert!(
            preserves_common_location(&common, &[primary_bind, common_bind, another_view]).is_err()
        );
    }
}
