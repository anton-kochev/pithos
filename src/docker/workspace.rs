//! The project directory appears inside every Pi container at the same
//! absolute path it has on the host, so build outputs, caches and messages
//! that carry absolute paths stay valid on both sides of the mount.

use std::{ffi::OsString, path::Path};

/// Container paths the image or Pithos owns. A workspace equal to one of them,
/// an ancestor of one, or inside one would hide or be hidden by it.
const RESERVED: &[&str] = &[
    "/home/pi",
    "/opt/pi-npm",
    "/opt/cargo",
    "/opt/rustup",
    "/usr/local/bin",
    "/usr/local/go",
    "/etc/pithos",
    "/run/pithos-broker",
    "/run/pithos-browser",
    "/run/pithos-web-search.sock",
    "/proc",
    "/sys",
    "/dev",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspacePathError {
    #[error("project path must be an absolute UTF-8 path")]
    Invalid,
    #[error(
        "shared Git mount must be the approved primary .git directory at its canonical host path"
    )]
    InvalidCommon,
    #[error(
        "project path {0} collides with {1} inside the Pi container; move the project elsewhere"
    )]
    Reserved(String, &'static str),
}

/// The container path for `workspace`: the same string, once it is absolute,
/// UTF-8 and clear of every reserved container path.
pub fn target(workspace: &Path) -> Result<&str, WorkspacePathError> {
    let path = workspace.to_str().ok_or(WorkspacePathError::Invalid)?;
    if !workspace.is_absolute() || path.contains('\0') {
        return Err(WorkspacePathError::Invalid);
    }
    if workspace.parent().is_none() {
        return Err(WorkspacePathError::Reserved(path.into(), "/"));
    }
    match RESERVED.iter().find(|reserved| {
        Path::new(reserved).starts_with(workspace) || workspace.starts_with(reserved)
    }) {
        Some(reserved) => Err(WorkspacePathError::Reserved(path.into(), reserved)),
        None => Ok(path),
    }
}

/// Same-path Pi binds. This checks Docker layout, not Git registration or
/// operator consent. Only a host admission decision may supply `common`.
#[derive(Clone, Copy)]
pub(crate) struct PiBinds<'a> {
    pub(crate) workdir: &'a str,
    common: Option<&'a str>,
}

impl<'a> PiBinds<'a> {
    pub(crate) fn new(
        workspace: &'a Path,
        common: Option<&'a Path>,
    ) -> Result<Self, WorkspacePathError> {
        let workdir = target(workspace)?;
        let common = common
            .map(|path| {
                let dest = target(path)?;
                let bundle = Path::new("/opt/pithos-commit");
                if [workspace, path]
                    .iter()
                    .any(|p| p.starts_with(bundle) || bundle.starts_with(p))
                    || path.file_name() != Some(std::ffi::OsStr::new(".git"))
                    || (path.starts_with(workspace) && path.parent() != Some(workspace))
                    || workspace.starts_with(path)
                    || dest
                        .split('/')
                        .skip(1)
                        .any(|s| matches!(s, "" | "." | ".."))
                {
                    return Err(WorkspacePathError::InvalidCommon);
                }
                Ok(dest)
            })
            .transpose()?;
        Ok(Self { workdir, common })
    }

    pub(crate) fn targets(self) -> impl Iterator<Item = &'a str> {
        std::iter::once(self.workdir).chain(self.common)
    }

    /// A container-local workflow hint, never used to authorize a host mount.
    pub(crate) fn linked_environment(self) -> Option<String> {
        self.common
            .filter(|common| Path::new(common).parent() != Some(Path::new(self.workdir)))
            .map(|common| {
                format!(
                    "PITHOS_LINKED_GIT_LAYOUT={}",
                    serde_json::json!([self.workdir, common])
                )
            })
    }
}

/// Whether a bind rooted here would contain the host path. Compare file
/// identity too, since spelling is not unique on case-insensitive hosts.
pub fn covers(root: &Path, path: &Path) -> std::io::Result<bool> {
    if path.starts_with(root) {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let root = std::fs::symlink_metadata(root)?;
        Ok(path.ancestors().any(|part| {
            std::fs::symlink_metadata(part)
                .is_ok_and(|m| m.dev() == root.dev() && m.ino() == root.ino())
        }))
    }
    #[cfg(not(unix))]
    Ok(false)
}

/// `--mount` value binding a [`target`]-checked path onto itself. Docker's CSV
/// quoting keeps spaces, commas, colons and quotes in either half intact.
pub fn mount(target: &str) -> OsString {
    let quoted = target.replace('"', "\"\"");
    format!("type=bind,\"source={quoted}\",\"target={quoted}\"").into()
}

/// `KEY=value` entries that make Git trust exactly this repository even when
/// the container user's UID differs from the files' owner (Docker Desktop shows
/// the mount root-owned). Git 2.39 honours this key from GIT_CONFIG_*.
pub fn git_safe_directory(workspace: &str) -> [String; 3] {
    [
        "GIT_CONFIG_COUNT=1".into(),
        "GIT_CONFIG_KEY_0=safe.directory".into(),
        format!("GIT_CONFIG_VALUE_0={workspace}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_host_paths_are_their_own_container_path() {
        for path in [
            "/Users/anton/sources/repos/budgetoid",
            "/home/anton/code/x",
            "/tmp/demo-ws",
            "/workspace/legacy",
            "/Users/a b/x,y:z\"q",
            "/home/pied",
            "/opt/other",
        ] {
            assert_eq!(target(Path::new(path)), Ok(path), "{path}");
        }
    }

    #[test]
    fn reserved_container_paths_and_their_relatives_are_refused() {
        for (path, reserved) in [
            ("/", "/"),
            ("/home", "/home/pi"),
            ("/home/pi", "/home/pi"),
            ("/home/pi/project", "/home/pi"),
            ("/opt", "/opt/pi-npm"),
            ("/usr", "/usr/local/bin"),
            ("/usr/local", "/usr/local/bin"),
            ("/etc/pithos/x", "/etc/pithos"),
            ("/run", "/run/pithos-broker"),
            ("/proc/1", "/proc"),
        ] {
            assert_eq!(
                target(Path::new(path)),
                Err(WorkspacePathError::Reserved(path.into(), reserved)),
                "{path}"
            );
        }
        assert_eq!(
            target(Path::new("relative/x")),
            Err(WorkspacePathError::Invalid)
        );
    }

    #[test]
    fn mount_binds_the_path_onto_itself_with_csv_quoting() {
        assert_eq!(
            mount("/Users/a b/x,y:z\"q"),
            "type=bind,\"source=/Users/a b/x,y:z\"\"q\",\"target=/Users/a b/x,y:z\"\"q\""
        );
    }

    #[test]
    fn trusted_primary_pins_its_direct_git_without_a_linked_workflow_hint() {
        let primary = Path::new("/src/api");
        let common = primary.join(".git");
        let layout = PiBinds::new(primary, Some(&common)).unwrap();
        assert_eq!(
            layout.targets().collect::<Vec<_>>(),
            ["/src/api", "/src/api/.git"]
        );
        assert_eq!(layout.linked_environment(), None);
    }

    #[test]
    fn pi_binds_only_add_the_selected_external_common_directory() {
        let checkout = Path::new("/src/api-a");
        let common = Path::new("/src/api/.git");
        let default = PiBinds::new(checkout, None).unwrap();
        assert_eq!(default.targets().collect::<Vec<_>>(), ["/src/api-a"]);
        let linked = PiBinds::new(checkout, Some(common)).unwrap();
        assert_eq!(
            linked.targets().collect::<Vec<_>>(),
            ["/src/api-a", "/src/api/.git"]
        );
        for invalid in [
            "/src/api",
            "/src/api-a/submodule/.git",
            "/opt/pithos-commit/.git",
            "/src/../other/.git",
            "relative/.git",
        ] {
            assert!(
                PiBinds::new(checkout, Some(Path::new(invalid))).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn git_trusts_exactly_the_workspace() {
        assert_eq!(
            git_safe_directory("/Users/a b/x"),
            [
                "GIT_CONFIG_COUNT=1".to_string(),
                "GIT_CONFIG_KEY_0=safe.directory".into(),
                "GIT_CONFIG_VALUE_0=/Users/a b/x".into(),
            ]
        );
    }
}
