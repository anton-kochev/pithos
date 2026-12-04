use std::fs;
use std::io;
use std::path::Path;

include!(concat!(env!("OUT_DIR"), "/embedded_installers.rs"));

/// The container entrypoint baked into the build context and, from there, into
/// every per-project image. Public because [`crate::fingerprint::compute`]
/// hashes it: the emitted Dockerfile's `COPY entrypoint.sh` overwrites the copy
/// carried by the base image, so the base image ID alone would not invalidate a
/// project's cache when only the launcher's copy of the script changes.
pub const ENTRYPOINT_SH: &[u8] = include_bytes!("../entrypoint.sh");

/// The container's Pi launcher, baked into every per-project image at
/// [`crate::dockerfile::PI_LAUNCH_PATH`]. Its bytes are hashed separately from
/// the base image so a launcher update invalidates cached project images.
pub const PI_LAUNCH_SH: &[u8] = include_bytes!("../scripts/pi-launch");

/// Pi patch scripts from `scripts/pi-patches/`, as (file name, content).
/// The emitted Dockerfile re-copies them over the base image's copies before
/// re-patching a pinned Pi, so a pithos newer than the local base ships its
/// own patches. [`pi_patches_fingerprint`] names them in the Dockerfile text,
/// which is what moves the cache keys when only a patch changes.
pub const PI_PATCHES: &[(&str, &[u8])] = &[(
    "suppress-prompt-template-display.mjs",
    include_bytes!("../scripts/pi-patches/suppress-prompt-template-display.mjs"),
)];

/// Fixed, image-owned commit workflow. Development tests and the companion
/// migration patch are deliberately not part of the runtime bundle.
pub const PITHOS_COMMIT_FILES: &[(&str, &[u8])] = &[
    ("LICENSE", include_bytes!("../commit/extension/LICENSE")),
    ("NOTICE.md", include_bytes!("../commit/extension/NOTICE.md")),
    ("index.ts", include_bytes!("../commit/extension/index.ts")),
    (
        "skills/conventional-commit/SKILL.md",
        include_bytes!("../commit/extension/skills/conventional-commit/SKILL.md"),
    ),
    (
        "src/commit.ts",
        include_bytes!("../commit/extension/src/commit.ts"),
    ),
    (
        "src/plan-state.ts",
        include_bytes!("../commit/extension/src/plan-state.ts"),
    ),
];

/// SHA-256 over the commit assets, included in both project image cache keys
/// through the emitted Dockerfile.
pub fn pithos_commit_fingerprint() -> String {
    files_fingerprint(PITHOS_COMMIT_FILES)
}

/// SHA-256 over [`PI_PATCHES`], names and contents length-framed.
pub fn pi_patches_fingerprint() -> String {
    files_fingerprint(PI_PATCHES)
}

/// SHA-256 over [`PI_GUILD_RUNTIME`], framed like [`pi_patches_fingerprint`].
/// Named in the Dockerfile text, so a changed overlay moves the cache keys.
pub fn pi_guild_runtime_fingerprint() -> String {
    files_fingerprint(PI_GUILD_RUNTIME)
}

fn files_fingerprint(files: &[(&str, &[u8])]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for (name, bytes) in files {
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name.as_bytes());
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Fixed build-only identity helper. Never invoke against a host or existing home.
pub const IDENTITY_IMAGE_PY: &[u8] = include_bytes!("docker/identity_image.py");

/// Materialize the docker build context into `dest`. Resulting tree:
///
/// ```text
/// <dest>/toolchains/<name>-install.sh             (mode 0o755 on unix, one per script in toolchains/)
/// <dest>/entrypoint.sh                            (mode 0o755 on unix)
/// <dest>/pi-launch                                (mode 0o755 on unix)
/// <dest>/pi-patches/<name>.mjs                    (mode 0o755 on unix, one per PI_PATCHES entry)
/// <dest>/pi-guild-runtime/<path>                  (mode 0o755 on unix, one per PI_GUILD_RUNTIME entry)
/// <dest>/pithos-commit/<path>                     (fixed runtime files and notices)
/// <dest>/pi-config/{prompts,skills,themes}/       (empty dirs)
/// ```
///
/// The pi-config dirs are intentionally empty: per FR-204, user customization
/// is bind-mounted at runtime, not baked. The dirs need to exist so
/// `COPY pi-config/ /opt/pi-defaults/` doesn't fail.
///
/// The toolchain installer set is discovered at compile time by `build.rs`
/// scanning the repo's `toolchains/` directory; adding `toolchains/<name>-install.sh`
/// is sufficient to bake a new installer into the launcher binary (NFR-13).
pub fn extract_to(dest: &Path) -> io::Result<()> {
    let toolchains = dest.join("toolchains");
    fs::create_dir_all(&toolchains)?;
    for (name, bytes) in INSTALLERS {
        write_executable(&toolchains.join(format!("{name}-install.sh")), bytes)?;
    }
    write_executable(&dest.join("entrypoint.sh"), ENTRYPOINT_SH)?;
    write_executable(&dest.join("pi-launch"), PI_LAUNCH_SH)?;
    let patches = dest.join("pi-patches");
    fs::create_dir_all(&patches)?;
    for (name, bytes) in PI_PATCHES {
        write_executable(&patches.join(name), bytes)?;
    }
    let guild_runtime = dest.join("pi-guild-runtime");
    for (relative, bytes) in PI_GUILD_RUNTIME {
        let path = guild_runtime.join(relative);
        fs::create_dir_all(path.parent().expect("runtime file has a parent"))?;
        write_executable(&path, bytes)?;
    }
    for (relative, bytes) in PITHOS_COMMIT_FILES {
        let path = dest.join("pithos-commit").join(relative);
        fs::create_dir_all(path.parent().expect("commit asset has a parent"))?;
        fs::write(path, bytes)?;
    }
    for sub in ["prompts", "skills", "themes"] {
        fs::create_dir_all(dest.join("pi-config").join(sub))?;
    }
    Ok(())
}

/// Extract only the fixed identity helper into a caller-owned build context.
/// This never executes it and must not be used as a runtime home repair.
pub fn extract_identity_to(dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    fs::write(dest.join("identity_image.py"), IDENTITY_IMAGE_PY)
}

/// Opt-in Pi build context; the legacy [`extract_to`] bundle is unchanged.
/// As with [`extract_to`], `dest` must be a caller-owned build staging directory.
pub fn extract_with_identity_to(dest: &Path) -> io::Result<()> {
    extract_to(dest)?;
    extract_identity_to(dest)
}

/// Installer content for the named toolchain, used by [`crate::fingerprint::compute`].
/// Returns `None` for unknown names — callers should pass keys validated by
/// [`crate::config::load`] (which restricts to the allowlist in `config::error`).
pub fn installer_bytes(name: &str) -> Option<&'static [u8]> {
    INSTALLERS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, bytes)| *bytes)
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn write_executable(path: &Path, content: &[u8]) -> io::Result<()> {
    fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_embedded_installer_is_non_empty_utf8() {
        // Data-driven over the build.rs-generated INSTALLERS list. The (name, bytes)
        // pairing is fixed at codegen time, so accidental swaps are structurally
        // impossible — we just sanity-check each entry is materially a script.
        assert!(!INSTALLERS.is_empty(), "no installers were embedded");
        for (name, bytes) in INSTALLERS {
            assert!(!bytes.is_empty(), "{name} installer is empty");
            std::str::from_utf8(bytes).unwrap_or_else(|e| {
                panic!("{name} installer is not utf-8: {e}");
            });
        }
    }

    #[test]
    fn installer_bytes_returns_each_embedded_installer_by_name() {
        for (name, bytes) in INSTALLERS {
            let got = installer_bytes(name).unwrap_or_else(|| panic!("{name} not found"));
            assert_eq!(got, *bytes, "{name} bytes mismatch");
        }
    }

    #[test]
    fn installer_bytes_returns_none_for_unknown_toolchain() {
        assert!(installer_bytes("__never_a_real_toolchain__").is_none());
    }

    #[test]
    fn extract_to_materializes_full_build_context_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        extract_to(dir.path()).expect("extract_to ok");

        let toolchains = dir.path().join("toolchains");
        for (name, _) in INSTALLERS {
            let p = toolchains.join(format!("{name}-install.sh"));
            assert!(p.is_file(), "missing {}", p.display());
            let meta = std::fs::metadata(&p).expect("stat");
            assert!(meta.len() > 0, "{} is empty", p.display());
            assert_executable(&p);
        }
        let entry = dir.path().join("entrypoint.sh");
        assert!(entry.is_file(), "missing entrypoint.sh");
        assert!(std::fs::metadata(&entry).expect("stat").len() > 0);
        assert_executable(&entry);

        assert!(!dir.path().join("pi-bun-compat.mjs").exists());

        for (name, bytes) in PI_PATCHES {
            let p = dir.path().join("pi-patches").join(name);
            assert_eq!(std::fs::read(&p).expect("read patch"), *bytes, "{name}");
            assert_executable(&p);
        }

        let launch = dir.path().join("pi-launch");
        assert_eq!(std::fs::read(&launch).expect("read launcher"), PI_LAUNCH_SH);
        assert_executable(&launch);

        for (relative, bytes) in PI_GUILD_RUNTIME {
            let p = dir.path().join("pi-guild-runtime").join(relative);
            assert_eq!(
                std::fs::read(&p).expect("read runtime"),
                *bytes,
                "{relative}"
            );
        }
        assert!(
            !dir.path()
                .join("pi-guild-runtime/versions/1.5.0/source.patch")
                .exists(),
            "provenance patches do not belong in the image"
        );

        for sub in ["prompts", "skills", "themes"] {
            let p = dir.path().join("pi-config").join(sub);
            assert!(p.is_dir(), "missing pi-config/{sub}");
            assert_eq!(
                std::fs::read_dir(&p).expect("readdir").count(),
                0,
                "{} should be empty",
                p.display()
            );
        }
    }

    #[test]
    fn commit_bundle_contains_only_current_runtime_files() {
        let expected = [
            "LICENSE",
            "NOTICE.md",
            "index.ts",
            "skills/conventional-commit/SKILL.md",
            "src/commit.ts",
            "src/plan-state.ts",
        ];
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("commit/extension");
        for extract in [extract_to, extract_with_identity_to] {
            let dir = tempfile::tempdir().expect("tempdir");
            extract(dir.path()).expect("extract build context");
            let bundle = dir.path().join("pithos-commit");
            for relative in expected {
                assert_eq!(
                    fs::read(bundle.join(relative))
                        .unwrap_or_else(|e| panic!("missing {relative}: {e}")),
                    fs::read(source.join(relative)).expect("source asset"),
                    "{relative}"
                );
            }
            fn relative_files(root: &Path, dir: &Path, files: &mut Vec<String>) {
                for entry in fs::read_dir(dir).expect("asset directory") {
                    let path = entry.expect("asset entry").path();
                    if path.is_dir() {
                        relative_files(root, &path, files);
                    } else {
                        files.push(
                            path.strip_prefix(root)
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .replace('\\', "/"),
                        );
                    }
                }
            }
            let mut files = Vec::new();
            relative_files(&bundle, &bundle, &mut files);
            files.sort();
            assert_eq!(files, expected);
        }
    }

    #[test]
    fn commit_bundle_fingerprint_covers_paths_and_contents() {
        let baseline = pithos_commit_fingerprint();
        let mut files = PITHOS_COMMIT_FILES.to_vec();
        files[0].0 = "different-name";
        assert_ne!(files_fingerprint(&files), baseline);
        files[0] = (PITHOS_COMMIT_FILES[0].0, b"different content");
        assert_ne!(files_fingerprint(&files), baseline);
    }

    #[test]
    fn pi_patches_embed_every_script_in_the_patch_dir() {
        // A new patch file must not be silently left out of the launcher.
        // Arrange
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/pi-patches");

        // Act
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .expect("readdir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf-8")
            })
            .filter(|name| name.ends_with(".mjs"))
            .collect();
        on_disk.sort();
        let mut embedded: Vec<String> = PI_PATCHES.iter().map(|(n, _)| n.to_string()).collect();
        embedded.sort();

        // Assert
        assert_eq!(embedded, on_disk);
        for (name, bytes) in PI_PATCHES {
            assert_eq!(
                std::fs::read(dir.join(name)).expect("read"),
                *bytes,
                "{name}"
            );
        }
    }

    #[cfg(unix)]
    fn assert_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o755,
            "{} should be 0o755, got {:o}",
            path.display(),
            mode
        );
    }

    #[cfg(not(unix))]
    fn assert_executable(_path: &Path) {}
}
