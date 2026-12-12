//! Ensuring the project's dev image (and optional browser image) exists.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use saphyr::YamlOwned;

use pithos::browser::{BrowserMode, BrowserSelection};
use pithos::output::{Style, narrate};

use super::args::RunMode;
use super::project_files::write_dockerfile;

/// Action to take after a fingerprint cache lookup, given the `--rebuild`
/// and `--no-build` flags. `Reuse(id)` short-circuits with the existing
/// image; `Build` falls through to the build path; `Abort` signals that
/// `--no-build` was set and no matching image exists (exit 4).
#[derive(Debug, PartialEq, Eq)]
enum BuildAction<'a> {
    Reuse(&'a str),
    Build,
    Abort,
}

/// Resolve the build decision from the run mode and fingerprint lookup.
/// Pure — no I/O. Total over its domain by construction of `RunMode`.
fn resolve_build_action(mode: RunMode, cached: Option<&str>) -> BuildAction<'_> {
    match (mode, cached) {
        (RunMode::Rebuild, _) => BuildAction::Build,
        (RunMode::NoBuild, None) => BuildAction::Abort,
        (RunMode::NoBuild, Some(id)) => BuildAction::Reuse(id),
        (RunMode::Default, Some(id)) => BuildAction::Reuse(id),
        (RunMode::Default, None) => BuildAction::Build,
    }
}

/// Narration body for the `--no-build` + cache-miss abort. Pure so the
/// wording is lockable in a unit test without reaching through `ensure_image`.
fn browser_build_command(browser: BrowserSelection) -> String {
    match browser.mode() {
        None => "pithos build".into(),
        Some(mode) => format!("pithos build --browser={}", mode.as_str()),
    }
}

fn abort_message(project: &str, browser: BrowserSelection) -> String {
    format!(
        "image pithos:{project} not found; run `{}` to create it (--no-build is set)",
        browser_build_command(browser)
    )
}

/// The project inputs `main` resolves once, before dispatch, and every
/// image-producing subcommand threads through unchanged. Grouped because they
/// only ever travel as a set: `run_build` forwards all five verbatim, and
/// `run_run` reads just `cwd` itself while passing the rest straight on.
#[derive(Clone, Copy)]
pub(crate) struct ProjectInputs<'a> {
    pub(crate) browser: BrowserSelection,
    pub(crate) cwd: &'a Path,
    pub(crate) yaml: &'a YamlOwned,
    pub(crate) pithos_bytes: &'a [u8],
    pub(crate) dockerfile_content: &'a str,
}

pub(crate) struct EnsuredImage {
    // All runs freeze the immutable ID, never the mutable project tag.
    pub(crate) tag: String,
    pub(crate) project: String,
}

/// Ensure `pithos:<project>` exists locally; build it if the fingerprint
/// cache misses or `--rebuild` is set. On `Err(ExitCode)`, diagnostic
/// output has already been narrated via `narrate(style, "» ERROR:", ...)`
/// — callers should just propagate the code, not re-narrate.
pub(crate) fn ensure_image(
    inputs: ProjectInputs<'_>,
    mode: RunMode,
    style: Style,
) -> Result<EnsuredImage, ExitCode> {
    let ProjectInputs {
        browser,
        cwd,
        yaml,
        pithos_bytes,
        dockerfile_content,
    } = inputs;
    let project = match pithos::project::name_from_path(cwd) {
        Some(n) => n,
        None => {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot derive project name from {}", cwd.display()),
            );
            return Err(ExitCode::from(1));
        }
    };

    let mut installers = BTreeMap::new();
    let toolchain_names: Vec<String> = pithos::dockerfile::toolchain_names(yaml).collect();
    for name in &toolchain_names {
        let Some(bytes) = pithos::embed::installer_bytes(name) else {
            narrate(
                style,
                "» ERROR:",
                &format!(
                    "no baked installer for toolchain {name:?} \
                     (config validator and embed bundle are out of sync)"
                ),
            );
            return Err(ExitCode::from(1));
        };
        installers.insert(name.clone(), bytes.to_vec());
    }
    let cache_only_browser = mode == RunMode::NoBuild && browser.mode().is_some();
    let base_lookup = if cache_only_browser {
        pithos::browser::cached_base_id()
    } else if mode == RunMode::NoBuild {
        pithos::docker::inspect_local_image_id(pithos::docker::BASE_IMAGE_REF)
    } else {
        pithos::docker::refresh_base_image()
    };
    let base_image_id = match base_lookup {
        Ok(id) => id,
        Err(e) => {
            let message = if cache_only_browser {
                format!(
                    "{e}; after restoring Docker access run `{}`",
                    browser_build_command(browser)
                )
            } else {
                e.to_string()
            };
            narrate(style, "» ERROR:", &message);
            return Err(ExitCode::from(if cache_only_browser { 4 } else { 1 }));
        }
    };
    let hash = pithos::fingerprint::compute(
        dockerfile_content,
        pithos_bytes,
        &installers,
        pithos::embed::PI_LAUNCH_SH,
        pithos::embed::ENTRYPOINT_SH,
        &base_image_id,
    );

    let version_labels: Vec<String> = toolchain_names
        .iter()
        .map(|name| pithos::fingerprint::version_label_key(name))
        .collect();
    let cached = match pithos::docker::find_image_by_fingerprint(&hash, &version_labels) {
        Ok(opt) => opt,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{e}"));
            return Err(ExitCode::from(1));
        }
    };
    let tag = format!("pithos:{project}");
    match resolve_build_action(mode, cached.as_deref()) {
        BuildAction::Reuse(id) => {
            if let Err(e) = pithos::docker::tag_image(id, &tag) {
                narrate(style, "» ERROR:", &format!("{e}"));
                return Err(ExitCode::from(1));
            }
            narrate(
                style,
                "»",
                &format!("cached image {id} matches fingerprint; reusing as {tag}"),
            );
            let tag = run_image_reference(id);
            return Ok(EnsuredImage { tag, project });
        }
        BuildAction::Abort => {
            narrate(style, "» ERROR:", &abort_message(&project, browser));
            return Err(ExitCode::from(4));
        }
        BuildAction::Build => {}
    }

    // Ordinary returns drop this public build context. Signal exits can leave
    // temporary build files for the OS to reap; browser secrets/services have
    // separate explicit signal cleanup and ownership-checked lease recovery.
    let context = match pithos::docker::stage_run_directory(cwd) {
        Ok(t) => t,
        Err(e) => {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot create build-context tempdir: {e}"),
            );
            return Err(ExitCode::from(1));
        }
    };
    if let Err(e) = pithos::embed::extract_to(context.path()) {
        narrate(
            style,
            "» ERROR:",
            &format!("cannot extract build context: {e}"),
        );
        return Err(ExitCode::from(1));
    }

    if browser.mode().is_some() {
        narrate(
            style,
            "» browser:",
            "preparing optional pinned client layer; missing npm artifacts will be downloaded during the build",
        );
        if let Err(e) = pithos::browser::assets::extract_to(context.path()) {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot extract browser assets: {e}"),
            );
            return Err(ExitCode::from(1));
        }
    }

    // Public .pithos.d/Dockerfile is informational and may be overwritten by
    // another invocation. Build only this invocation's fingerprinted snapshot.
    let dockerfile_path = context.path().join("Dockerfile");
    write_dockerfile(&dockerfile_path, dockerfile_content, style)?;

    // First pass: fingerprint label only. Installer RUN steps populate
    // /opt/pithos-versions/<tc> inside the image as a side-effect.
    match pithos::docker::build_request(
        pithos::docker::BuildRequest {
            context: context.path(),
            dockerfile: &dockerfile_path,
            project: &project,
            fingerprint: &hash,
            extra_labels: &BTreeMap::new(),
        },
        style,
    ) {
        Ok(()) => {}
        Err(pithos::docker::BuildError::Spawn(e)) => {
            narrate(style, "» ERROR:", &format!("docker build: {e}"));
            return Err(ExitCode::from(1));
        }
        Err(pithos::docker::BuildError::NonZero { code, tail }) => {
            let code_str = code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into());
            narrate(
                style,
                "» ERROR:",
                &format!(
                    "docker build failed (exit {code_str}); last {} lines:",
                    tail.len()
                ),
            );
            for line in &tail {
                eprintln!("{}", pithos::output::format_docker_line(line, style));
            }
            // Exit 3 is reserved for first-pass user-config-caused build failure.
            return Err(ExitCode::from(3));
        }
    }

    if toolchain_names.is_empty() {
        // Nothing to extract; single-pass is sufficient.
        return finish_built_image(project, &hash, &[], style);
    }

    let first_pass = finish_built_image(project.clone(), &hash, &[], style)?;
    rebuild_with_version_labels(
        &toolchain_names,
        context.path(),
        &dockerfile_path,
        &project,
        &hash,
        &first_pass.tag,
        style,
    )?;
    finish_built_image(project, &hash, &version_labels, style)
}

fn run_image_reference(id: &str) -> String {
    id.into()
}

fn finish_built_image(
    project: String,
    hash: &str,
    version_labels: &[String],
    style: Style,
) -> Result<EnsuredImage, ExitCode> {
    // Another invocation may retag pithos:<project> between build and run. Query
    // the intended fingerprint rather than trusting that mutable tag for the
    // client/server compatibility contract.
    match pithos::docker::find_image_by_fingerprint(hash, version_labels) {
        Ok(Some(id)) => Ok(EnsuredImage {
            tag: run_image_reference(&id),
            project,
        }),
        _ => {
            narrate(
                style,
                "» ERROR:",
                "cannot resolve the dev image by fingerprint; rebuild and retry",
            );
            Err(ExitCode::from(1))
        }
    }
}

/// Second pass: read resolved versions from the first-pass image, then
/// rebuild with `dev.pithos.<tc>-version=<v>` labels stacked on top of the
/// fingerprint label. BuildKit cache-hits every layer; the `pithos:<project>`
/// tag gets reassigned to the new (labeled) image without re-doing work.
///
/// All failure modes here are internal-error exits (code 1), not user-build
/// failures (code 3) — an installer or launcher contract violation, not a
/// broken `.pithos`.
fn rebuild_with_version_labels(
    toolchain_names: &[String],
    context: &Path,
    dockerfile_path: &Path,
    project: &str,
    hash: &str,
    tag: &str,
    style: Style,
) -> Result<(), ExitCode> {
    let versions = match pithos::docker::extract_versions(tag, toolchain_names) {
        Ok(v) => v,
        Err(e) => {
            narrate(
                style,
                "» ERROR:",
                &format!("internal: version extraction failed: {e}"),
            );
            return Err(ExitCode::from(1));
        }
    };

    // BTreeMap iteration is sort-by-key, so the narration is deterministic.
    let resolved: Vec<String> = versions
        .iter()
        .map(|(name, version)| format!("{name}={version}"))
        .collect();
    narrate(style, "»", &format!("resolved: {}", resolved.join(", ")));

    let mut extra_labels: BTreeMap<String, String> = BTreeMap::new();
    for (name, version) in &versions {
        extra_labels.insert(
            pithos::fingerprint::version_label_key(name),
            version.clone(),
        );
    }

    match pithos::docker::build_request(
        pithos::docker::BuildRequest {
            context,
            dockerfile: dockerfile_path,
            project,
            fingerprint: hash,
            extra_labels: &extra_labels,
        },
        style,
    ) {
        Ok(()) => Ok(()),
        Err(pithos::docker::BuildError::Spawn(e)) => {
            narrate(
                style,
                "» ERROR:",
                &format!("internal: metadata rebuild failed: {e}"),
            );
            Err(ExitCode::from(1))
        }
        Err(pithos::docker::BuildError::NonZero { code, tail }) => {
            let code_str = code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into());
            narrate(
                style,
                "» ERROR:",
                &format!(
                    "internal: metadata rebuild failed (exit {code_str}); last {} lines:",
                    tail.len()
                ),
            );
            for line in &tail {
                eprintln!("{}", pithos::output::format_docker_line(line, style));
            }
            Err(ExitCode::from(1))
        }
    }
}

pub(crate) fn prepare_browser_image(
    browser: BrowserSelection,
    mode: RunMode,
    style: Style,
) -> Result<Option<String>, ExitCode> {
    if !browser.mode().is_some_and(BrowserMode::uses_sidecar_image) {
        return Ok(None);
    }
    pithos::browser::ensure_image(mode == RunMode::NoBuild, mode == RunMode::Rebuild, style)
        .map(Some)
        .map_err(|e| {
            let message = if matches!(e, pithos::browser::BrowserError::CacheMiss) {
                format!(
                    "browser image is not cached; run `{}` to prepare it (--no-build is set)",
                    browser_build_command(browser)
                )
            } else {
                e.to_string()
            };
            narrate(style, "» ERROR:", &message);
            ExitCode::from(if matches!(e, pithos::browser::BrowserError::CacheMiss) {
                4
            } else {
                1
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_build_action_rebuild_with_cache_builds() {
        // --rebuild overrides a cache hit → build
        assert_eq!(
            resolve_build_action(RunMode::Rebuild, Some("abc123")),
            BuildAction::Build
        );
    }

    #[test]
    fn resolve_build_action_rebuild_without_cache_builds() {
        assert_eq!(
            resolve_build_action(RunMode::Rebuild, None),
            BuildAction::Build
        );
    }

    #[test]
    fn resolve_build_action_no_build_with_cache_reuses() {
        // --no-build + cache hit → reuse, don't build
        assert_eq!(
            resolve_build_action(RunMode::NoBuild, Some("abc123")),
            BuildAction::Reuse("abc123")
        );
    }

    #[test]
    fn resolve_build_action_no_build_without_cache_aborts() {
        // --no-build + cache miss → exit 4 signal
        assert_eq!(
            resolve_build_action(RunMode::NoBuild, None),
            BuildAction::Abort
        );
    }

    #[test]
    fn resolve_build_action_default_with_cache_reuses() {
        assert_eq!(
            resolve_build_action(RunMode::Default, Some("abc123")),
            BuildAction::Reuse("abc123")
        );
    }

    #[test]
    fn resolve_build_action_default_without_cache_builds() {
        assert_eq!(
            resolve_build_action(RunMode::Default, None),
            BuildAction::Build
        );
    }

    #[test]
    fn abort_message_mentions_pithos_build_and_flag_and_project() {
        // Lock the three user-facing tokens so the guidance can't silently
        // drift — CI runners grep for "pithos build" to diagnose exit 4.
        let m = abort_message("widgets", BrowserSelection::Disabled);
        assert!(m.contains("pithos build"), "missing 'pithos build': {m}");
        assert!(m.contains("--no-build"), "missing '--no-build': {m}");
        assert!(m.contains("widgets"), "missing project name: {m}");
    }

    #[test]
    fn every_run_freezes_the_immutable_client_image() {
        assert_eq!(run_image_reference("sha256:expected"), "sha256:expected");
    }
}
