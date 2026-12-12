//! `pithos worktree trust | untrust`.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::env;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io;
use std::process::ExitCode;

use pithos::output::{Style, narrate};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::cli::prompt::prompt_confirm;

/// `pithos worktree trust | untrust`, run in the primary checkout.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn run_worktree_trust(trust: bool, style: Style) -> ExitCode {
    use std::io::IsTerminal;
    let result = (|| -> io::Result<ExitCode> {
        let cwd = env::current_dir()?;
        if !trust {
            let message = if pithos::worktree_trust::untrust(&cwd)? {
                "Shared Git access revoked for future launches. Running containers keep their mounts until removed."
            } else {
                "This repository was not trusted."
            };
            narrate(style, "» worktree:", message);
            return Ok(ExitCode::SUCCESS);
        }
        if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            return Err(io::Error::other(
                "worktree trust needs an interactive terminal",
            ));
        }
        let primary = pithos::worktree_trust::Primary::at(&cwd)?;
        for line in [
            format!("Repository: {}", primary.path().display()),
            format!("Shared Git directory: {}", primary.common().display()),
            "Pi sessions in this repository's linked worktrees will get read-write access to the shared Git directory. They can change any branch, hook or config there, not only through /commit.".into(),
            "Keep the repository, its .git and the worktree paths in place while sessions run. Pithos checks them before launch but cannot stop them moving later.".into(),
        ] {
            narrate(style, "» worktree:", &line);
        }
        if !prompt_confirm("Trust this repository? [y/N]:", style) {
            narrate(style, "» worktree:", "Cancelled; nothing was saved.");
            return Ok(ExitCode::from(1));
        }
        pithos::worktree_trust::trust(&primary)?;
        narrate(
            style,
            "» worktree:",
            "Trusted. New Pi launches from its linked worktrees get shared Git access.",
        );
        Ok(ExitCode::SUCCESS)
    })();
    result.unwrap_or_else(|e| {
        narrate(style, "» ERROR:", &format!("worktree: {e}"));
        ExitCode::from(1)
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn run_worktree_trust(_trust: bool, style: Style) -> ExitCode {
    narrate(
        style,
        "» ERROR:",
        "worktree: shared Git is supported only on Linux and macOS",
    );
    ExitCode::from(2)
}
