//! `pithos build`: ensure images without launching.

use std::process::ExitCode;

use pithos::output::Style;

use crate::cli::args::RunMode;
use crate::cli::image::{ProjectInputs, ensure_image, prepare_browser_image};

pub(crate) fn run_build(inputs: ProjectInputs<'_>, rebuild: bool, style: Style) -> ExitCode {
    // `build` never aborts: --no-build is a `run`-only flag, so NoBuild is
    // unreachable here by construction. Collapsing to Default/Rebuild keeps
    // that invariant in the type system.
    let mode = if rebuild {
        RunMode::Rebuild
    } else {
        RunMode::Default
    };
    match ensure_image(inputs, mode, style) {
        Ok(_) => match prepare_browser_image(inputs.browser, mode, style) {
            Ok(_) => ExitCode::SUCCESS,
            Err(code) => code,
        },
        Err(code) => code,
    }
}
