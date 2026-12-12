//! `pithos rebuild-base`: build `Dockerfile.base` locally for dev iteration.

use std::path::Path;
use std::process::ExitCode;

use pithos::output::{Style, narrate};

/// Build `Dockerfile.base` in `cwd` into the local `ghcr.io/anton-kochev/pithos:base`
/// tag, for dev-iteration use. `cwd` must be the pithos source tree (the
/// repository checkout where `Dockerfile.base` lives at the root).
///
/// Exit codes:
/// - 2 if `Dockerfile.base` is not found in `cwd` (wrong directory).
/// - 1 if `docker build` fails to spawn or returns non-zero.
/// - 0 on success, after narrating the newly-resolved Image ID.
pub(crate) fn run_rebuild_base(cwd: &Path, style: Style) -> ExitCode {
    let dockerfile_base = cwd.join("Dockerfile.base");
    if !dockerfile_base.exists() {
        narrate(
            style,
            "» ERROR:",
            &format!(
                "must be run from the pithos source tree (Dockerfile.base not found in {})",
                cwd.display()
            ),
        );
        return ExitCode::from(2);
    }

    narrate(
        style,
        "»",
        &format!("building {} ...", pithos::docker::BASE_IMAGE_REF),
    );
    match pithos::docker::build_base(cwd, style) {
        Ok(()) => {}
        Err(pithos::docker::BuildError::Spawn(e)) => {
            narrate(style, "» ERROR:", &format!("docker build: {e}"));
            return ExitCode::from(1);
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
            return ExitCode::from(1);
        }
    }

    match pithos::docker::inspect_image_id(pithos::docker::BASE_IMAGE_REF) {
        Ok(id) => {
            narrate(
                style,
                "»",
                &format!("rebuilt {} -> {id}", pithos::docker::BASE_IMAGE_REF),
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            // Build succeeded but inspect failed — unusual, but report rather
            // than masking with a success exit.
            narrate(
                style,
                "» ERROR:",
                &format!("build succeeded but inspect failed: {e}"),
            );
            ExitCode::from(1)
        }
    }
}
