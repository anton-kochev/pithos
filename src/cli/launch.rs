//! Top-level dispatch from a parsed [`Subcommand`] to its handler.

use std::env;
use std::process::ExitCode;

use pithos::browser::BrowserSelection;
use pithos::output::{Style, narrate};

use super::args::{AuthAction, RejectKind, Subcommand, USAGE};
use super::cmd::auth::run_auth;
use super::cmd::build::run_build;
use super::cmd::clean::run_clean;
use super::cmd::info::run_info;
use super::cmd::rebuild_base::run_rebuild_base;
use super::cmd::run::run_run;
use super::cmd::worktree::run_worktree_trust;
use super::help::{help_text, version_text};
use super::image::ProjectInputs;
use super::project_files::{read_pithos, write_dockerfile};

pub(crate) fn launch(subcommand: Subcommand) -> ExitCode {
    let style = Style::detect();

    // Fail fast on parser rejections before any I/O — typos like `pithos buidl`
    // or `pithos build --nope` shouldn't require a `.pithos` file or mutate
    // `.pithos.d/Dockerfile`.
    if let Subcommand::Reject { kind, value } = &subcommand {
        match kind {
            RejectKind::Subcommand => {
                narrate(style, "» ERROR:", &format!("unknown subcommand: {value}"))
            }
            RejectKind::Flag => narrate(style, "» ERROR:", &format!("unknown flag: {value}")),
            RejectKind::Usage => narrate(style, "» ERROR:", value),
        }
        narrate(style, "»", USAGE);
        return ExitCode::from(2);
    }

    // Discovery subcommands short-circuit before any I/O — no `.pithos`, no
    // Dockerfile emission, no daemon probe. Output goes to stdout (Unix
    // convention for requested output), distinct from stderr narration.
    match &subcommand {
        Subcommand::Help => {
            println!("{}", help_text());
            return ExitCode::SUCCESS;
        }
        Subcommand::Version => {
            println!("{}", version_text());
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    // Host-only: no daemon, no `.pithos`, no Dockerfile.
    if let Subcommand::WorktreeTrust { trust } = subcommand {
        return run_worktree_trust(trust, style);
    }

    // Auth management short-circuits before `.pithos` / Dockerfile emission;
    // only `--from-project` talks to the Docker daemon.
    if let Subcommand::Auth(action) = subcommand {
        if matches!(
            action,
            AuthAction::Import {
                from_project: true,
                ..
            }
        ) {
            if let Err(code) = require_daemon(style) {
                return code;
            }
        }
        return run_auth(action, style);
    }

    // Clean needs the daemon but neither cwd resolution nor Dockerfile emit —
    // short-circuiting here keeps the prelude single-purpose for build/run/info.
    if let Subcommand::Clean { all } = &subcommand {
        let all = *all;
        if let Err(code) = require_daemon(style) {
            return code;
        }
        return run_clean(all, style);
    }

    // RebuildBase short-circuits like Clean: needs the daemon, but does not
    // touch `.pithos`, does not emit a per-project Dockerfile, and resolves
    // its context from the cwd of the pithos source tree (not a project dir).
    if matches!(subcommand, Subcommand::RebuildBase) {
        if let Err(code) = require_daemon(style) {
            return code;
        }
        let cwd = match env::current_dir() {
            Ok(p) => p,
            Err(e) => {
                narrate(style, "» ERROR:", &format!("cannot read cwd: {e}"));
                return ExitCode::from(1);
            }
        };
        return run_rebuild_base(&cwd, style);
    }

    let cwd = match env::current_dir() {
        Ok(p) => p,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("cannot read cwd: {e}"));
            return ExitCode::from(1);
        }
    };
    let pithos_bytes = match read_pithos(&cwd, style) {
        Ok(b) => b,
        Err(code) => return code,
    };
    let yaml = match pithos::config::load(&pithos_bytes) {
        Ok(y) => y,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{e}"));
            return ExitCode::from(2);
        }
    };
    // Both keys only ever worked in the removed broker mode.
    if matches!(subcommand, Subcommand::Run { .. }) {
        if let Some(key) = pithos::config::removed_broker_key(&yaml) {
            narrate(
                style,
                "» ERROR:",
                &format!(".pithos {key}: was removed with broker mode; delete the block"),
            );
            return ExitCode::from(2);
        }
    }
    // The project is mounted at its own path; refuse one the container owns.
    if matches!(subcommand, Subcommand::Run { .. }) {
        if let Err(e) = pithos::docker::workspace::target(&cwd) {
            narrate(style, "» ERROR:", &e.to_string());
            return ExitCode::from(2);
        }
    }
    let dockerfile_path = cwd.join(".pithos.d").join("Dockerfile");
    let browser = match &subcommand {
        Subcommand::Run { browser, .. } | Subcommand::Build { browser, .. } => *browser,
        _ => BrowserSelection::Disabled,
    };
    let dockerfile_content = pithos::dockerfile::emit_with_browser(&yaml, browser.client_layer());
    let extensions_manifest_path = cwd.join(".pithos.d").join("extensions.list");
    let extensions_manifest_content = pithos::extensions::manifest(&yaml);
    if subcommand.writes_dockerfile() {
        if let Err(code) = write_dockerfile(&dockerfile_path, &dockerfile_content, style) {
            return code;
        }
        if let Err(code) = write_dockerfile(
            &extensions_manifest_path,
            &extensions_manifest_content,
            style,
        ) {
            return code;
        }
    }

    if subcommand.requires_daemon() {
        if let Err(code) = require_daemon(style) {
            return code;
        }
    }

    let inputs = ProjectInputs {
        browser,
        cwd: &cwd,
        yaml: &yaml,
        pithos_bytes: &pithos_bytes,
        dockerfile_content: &dockerfile_content,
    };
    match subcommand {
        Subcommand::Build { rebuild, .. } => run_build(inputs, rebuild, style),
        Subcommand::Run {
            mode,
            target,
            tmux,
            clone,
            ..
        } => run_run(inputs, mode, &target, tmux, clone, style),
        Subcommand::Info => run_info(&cwd, &yaml, &pithos_bytes, &dockerfile_content, style),
        Subcommand::SessionsMigrate { merge } => match pithos::sessions::migrate(&cwd, merge) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                narrate(style, "» ERROR:", &e.to_string());
                ExitCode::from(1)
            }
        },
        Subcommand::Auth(_)
        | Subcommand::Clean { .. }
        | Subcommand::RebuildBase
        | Subcommand::WorktreeTrust { .. } => {
            unreachable!("handled by short-circuit above")
        }
        Subcommand::Help | Subcommand::Version => {
            unreachable!("handled by fail-fast guard above")
        }
        Subcommand::Reject { .. } => unreachable!("handled by fail-fast guard above"),
    }
}

/// Probe the Docker daemon and translate the outcome into an exit code
/// + user-facing narration via the pure `classify_probe` helper.
fn require_daemon(style: Style) -> Result<(), ExitCode> {
    match pithos::docker::probe_daemon(std::time::Duration::from_secs(3)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let (code, message) = pithos::docker::classify_probe(&e);
            narrate(style, "» ERROR:", message);
            Err(ExitCode::from(code))
        }
    }
}
