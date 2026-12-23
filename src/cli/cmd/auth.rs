//! `pithos auth import [path | --from-project] [--provider <name>]... [--yes] | status | logout <provider>`.

use std::process::ExitCode;

use pithos::output::{Style, narrate};

use crate::cli::args::AuthAction;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::cli::prompt::prompt_confirm;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn run_auth(action: AuthAction, style: Style) -> ExitCode {
    match action {
        AuthAction::Import {
            from_project,
            path,
            providers,
            yes,
        } => run_import(from_project, path, &providers, yes, style),
        AuthAction::Status => run_status(style),
        AuthAction::Logout { provider } => run_logout(&provider, style),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn run_auth(_action: AuthAction, style: Style) -> ExitCode {
    narrate(
        style,
        "» ERROR:",
        "auth: host-held LLM credentials are supported only on macOS (and Linux storage)",
    );
    ExitCode::from(2)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_import(
    from_project: bool,
    path: Option<String>,
    provider_names: &[String],
    yes: bool,
    style: Style,
) -> ExitCode {
    use pithos::llm_broker::{ImportChange, ProviderId};
    use std::io::IsTerminal;

    let mut filter = Vec::new();
    for name in provider_names {
        let Some(provider) = ProviderId::parse(name) else {
            narrate(
                style,
                "» ERROR:",
                &format!(
                    "auth import: unknown provider {name:?} (expected one of: {})",
                    ProviderId::names()
                ),
            );
            return ExitCode::from(2);
        };
        if !filter.contains(&provider) {
            filter.push(provider);
        }
    }

    let plan = if from_project {
        read_project_volume_auth()
            .and_then(|bytes| pithos::llm_broker::prepare_import_from_bytes(&bytes, &filter))
    } else {
        let source = match path {
            Some(p) => std::path::PathBuf::from(p),
            None => match std::env::var_os("HOME").map(std::path::PathBuf::from) {
                Some(home) if home.is_absolute() => home.join(".pi/agent/auth.json"),
                _ => {
                    narrate(style, "» ERROR:", "auth import: cannot locate host HOME");
                    return ExitCode::from(1);
                }
            },
        };
        pithos::llm_broker::prepare_import_from_file(&source, &filter)
    };

    let mut plan = match plan {
        Ok(plan) => plan,
        Err(error) => {
            narrate(style, "» ERROR:", &format!("auth import: {error}"));
            return ExitCode::from(1);
        }
    };

    if plan.candidates.is_empty() {
        if !plan.unchanged.is_empty() {
            let names: Vec<&str> = plan.unchanged.iter().map(|p| p.as_str()).collect();
            narrate(
                style,
                "» auth:",
                &format!(
                    "already up to date on host ({}); nothing to import",
                    names.join(", ")
                ),
            );
            return ExitCode::SUCCESS;
        }
        narrate(
            style,
            "» ERROR:",
            &format!(
                "auth import: no new or changed supported logins found ({})",
                ProviderId::names()
            ),
        );
        return ExitCode::from(1);
    }

    if plan.needs_google_client() {
        match read_google_client_from_image().and_then(|(client, image_ref)| {
            plan.set_google_client(client)?;
            Ok(image_ref)
        }) {
            Ok(image_ref) => {
                narrate(
                    style,
                    "» auth:",
                    &format!("read Google OAuth client config from {image_ref}"),
                );
            }
            Err(error) => {
                narrate(
                    style,
                    "» ERROR:",
                    &format!("auth import (google-ai-ultra): {error}"),
                );
                return ExitCode::from(1);
            }
        }
    }

    narrate(
        style,
        "» auth:",
        "ready to import into ~/.config/pithos/llm/auth.json:",
    );
    for candidate in &plan.candidates {
        let kind = match candidate.change {
            ImportChange::New => "new",
            ImportChange::Updated => "changed",
        };
        narrate(
            style,
            "» auth:",
            &format!(
                "  {} ({kind}) — {}",
                candidate.provider.as_str(),
                candidate.identity
            ),
        );
        if candidate.identity_changed() {
            let prev = candidate.previous_identity.as_deref().unwrap_or("unknown");
            narrate(
                style,
                "» WARNING:",
                &format!(
                    "{} identity CHANGED from [{prev}] to [{}] — verify this is your own account before confirming!",
                    candidate.provider.as_str(),
                    candidate.identity
                ),
            );
        }
    }
    if !plan.unchanged.is_empty() {
        let names: Vec<&str> = plan.unchanged.iter().map(|p| p.as_str()).collect();
        narrate(
            style,
            "» auth:",
            &format!("unchanged on host (skipped): {}", names.join(", ")),
        );
    }
    if !plan.skipped_placeholders.is_empty() {
        let skipped: Vec<&str> = plan
            .skipped_placeholders
            .iter()
            .map(|p| p.as_str())
            .collect();
        narrate(
            style,
            "» auth:",
            &format!(
                "kept existing host login for placeholder entries: {}",
                skipped.join(", ")
            ),
        );
    }
    if !plan.ignored_unsupported.is_empty() {
        narrate(
            style,
            "» auth:",
            &format!(
                "ignored unsupported providers (kept in source only): {}",
                plan.ignored_unsupported.join(", ")
            ),
        );
    }

    if !yes {
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            narrate(
                style,
                "» ERROR:",
                "auth import needs an interactive terminal to confirm account identities (or pass --yes)",
            );
            return ExitCode::from(1);
        }
        if !prompt_confirm(
            "Verify the account identities above match your login. Import? [y/N]:",
            style,
        ) {
            narrate(style, "» auth:", "Cancelled; nothing was saved.");
            return ExitCode::from(1);
        }
    }

    match pithos::llm_broker::apply_import(&plan) {
        Ok(imported) => {
            let names: Vec<&str> = imported.iter().map(|p| p.as_str()).collect();
            narrate(
                style,
                "» auth:",
                &format!(
                    "imported {} into ~/.config/pithos/llm/auth.json (0600)",
                    names.join(", ")
                ),
            );
            if cfg!(target_os = "macos") {
                narrate(
                    style,
                    "» auth:",
                    "The next `pithos` start removes the volume copy for these providers. To re-login later, run `/login` inside Pi, then run `pithos auth import --from-project` (the next start's cleanup then removes the volume copy).",
                );
            } else {
                narrate(
                    style,
                    "» auth:",
                    "Saved on host. Note: the LLM broker currently runs on macOS only, so launches on this OS will not activate host-held credentials or retire the project volume copy.",
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            narrate(style, "» ERROR:", &format!("auth import: {error}"));
            ExitCode::from(1)
        }
    }
}

/// Read `/volume/.pi/agent/auth.json` from `pithos-home-<project>` using the
/// trusted base image (never the project image, since `.pithos.d/Dockerfile`
/// is writable by Pi).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_project_volume_auth() -> Result<Vec<u8>, String> {
    use std::process::{Command, Stdio};

    let cwd = std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?;
    let project = pithos::project::name_from_path(&cwd)
        .ok_or_else(|| format!("cannot derive project name from {}", cwd.display()))?;
    let volume = format!("pithos-home-{project}");

    let inspect_vol = Command::new("docker")
        .args(["volume", "inspect", &volume])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("docker volume inspect: {e}"))?;
    if !inspect_vol.status.success() {
        return Err(format!(
            "project home volume {volume} does not exist; run `pithos` and `/login` in this project first"
        ));
    }

    let base_image = pithos::docker::BASE_IMAGE_REF;
    let inspect_base = Command::new("docker")
        .args(["image", "inspect", base_image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("docker image inspect: {e}"))?;
    if !inspect_base.success() {
        return Err(format!(
            "trusted base image {base_image} is not present locally; run `pithos build` first"
        ));
    }

    const READ_AUTH_PY: &str = r#"import os, sys
path = "/volume/.pi/agent/auth.json"
if os.path.islink(path) or not os.path.isfile(path):
    sys.stderr.write("no auth.json found in project volume\n")
    sys.exit(3)
with open(path, "rb") as f:
    data = f.read(128 * 1024 + 1)
if len(data) > 128 * 1024:
    sys.stderr.write("auth.json in project volume exceeds 128 KiB\n")
    sys.exit(4)
sys.stdout.buffer.write(data)
"#;

    let output = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user",
            "501:20",
            "--entrypoint",
            "/usr/bin/python3",
            "--mount",
        ])
        .arg(format!(
            "type=volume,source={volume},target=/volume,readonly,volume-nocopy"
        ))
        .arg(base_image)
        .args(["-c", READ_AUTH_PY])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("docker run: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("cannot read auth.json from {volume}")
        } else {
            format!("{volume}: {detail}")
        });
    }
    Ok(output.stdout)
}

/// Extract Pi's public Google Desktop OAuth client ID and secret from
/// `client-identity.js`. Tries the current project image (`pithos:<project>`,
/// which holds the pinned Pi version the user logged in with) first, then
/// falls back to `BASE_IMAGE_REF`. Returns `(client, image_ref)`.
///
/// Trust note: `GOOGLE_TOKEN_URL` (`https://oauth2.googleapis.com/token`) is
/// hardcoded in the host broker, so a forged client ID/secret in a project
/// image can only cause Google to reject refresh; it cannot redirect the
/// refresh token or DPoP proof to another host.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_google_client_from_image() -> Result<(pithos::llm_broker::GoogleClient, String), String> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(project) = pithos::project::name_from_path(&cwd) {
            candidates.push(format!("pithos:{project}"));
        }
    }
    candidates.push(pithos::docker::BASE_IMAGE_REF.to_owned());

    let mut errors = Vec::new();
    for image in &candidates {
        match read_google_client_in(image) {
            Ok(client) => return Ok((client, image.clone())),
            Err(reason) => errors.push(reason),
        }
    }
    Err(format!(
        "could not read Pi's client-identity.js ({}); run `pithos build` in a project pinning a Pi version with Google AI Ultra support",
        errors.join("; ")
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_google_client_in(image: &str) -> Result<pithos::llm_broker::GoogleClient, String> {
    use std::process::{Command, Stdio};

    let inspect = Command::new("docker")
        .args(["image", "inspect", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("docker image inspect {image}: {e}"))?;
    if !inspect.success() {
        return Err(format!("{image}: image not present locally"));
    }

    const READ_CLIENT_PY: &str = r#"import os, sys
path = "/opt/pi-npm/lib/node_modules/@earendil-works/pi-coding-agent/dist/core/client-identity.js"
if os.path.islink(path) or not os.path.isfile(path):
    sys.stderr.write("client-identity.js not found\n")
    sys.exit(3)
with open(path, "rb") as f:
    data = f.read(64 * 1024 + 1)
if len(data) > 64 * 1024:
    sys.stderr.write("client-identity.js exceeds 64 KiB\n")
    sys.exit(4)
sys.stdout.buffer.write(data)
"#;

    let output = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user",
            "501:20",
            "--entrypoint",
            "/usr/bin/python3",
            image,
            "-c",
            READ_CLIENT_PY,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("docker run {image}: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("{image}: cannot read client-identity.js")
        } else {
            format!("{image}: {detail}")
        });
    }
    let js = String::from_utf8(output.stdout)
        .map_err(|_| format!("{image}: client-identity.js is not UTF-8"))?;
    pithos::llm_broker::parse_google_client_identity(&js).map_err(|e| format!("{image}: {e}"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_status(style: Style) -> ExitCode {
    use pithos::llm_broker::{HostStatus, TokenExpiryState};

    match pithos::llm_broker::host_status() {
        HostStatus::Unconfigured => {
            println!(
                "Host LLM credentials: not configured (~/.config/pithos/llm/auth.json absent)"
            );
            println!("Import from a project volume: pithos auth import --from-project");
            println!("Import from a file:           pithos auth import [path]");
            ExitCode::SUCCESS
        }
        HostStatus::UnsafePath => {
            narrate(
                style,
                "» ERROR:",
                "~/.config/pithos/llm must be 0700 and auth.json 0600 (host-owned, no links)",
            );
            ExitCode::from(1)
        }
        HostStatus::Invalid(reason) => {
            narrate(
                style,
                "» ERROR:",
                &format!("~/.config/pithos/llm/auth.json is unusable: {reason}"),
            );
            ExitCode::from(1)
        }
        HostStatus::Configured(providers) => {
            println!("Host LLM credentials (~/.config/pithos/llm/auth.json):");
            for entry in providers {
                let state = match entry.state {
                    TokenExpiryState::Valid { remaining_minutes } if remaining_minutes >= 60 => {
                        format!(
                            "valid ({}h {}m remaining)",
                            remaining_minutes / 60,
                            remaining_minutes % 60
                        )
                    }
                    TokenExpiryState::Valid { remaining_minutes } => {
                        format!("valid ({remaining_minutes}m remaining)")
                    }
                    TokenExpiryState::ExpiringSoon => {
                        "expiring soon (will refresh on next request)".into()
                    }
                    TokenExpiryState::Expired => "expired (will refresh on next request)".into(),
                    TokenExpiryState::NoExpiry => "stored".into(),
                };
                let suffix = if entry.missing_client {
                    " — missing Google client config; re-run `pithos auth import`"
                } else {
                    ""
                };
                let kind = match entry.state {
                    TokenExpiryState::NoExpiry => "api_key",
                    _ => "oauth",
                };
                println!(
                    "  {:<18} {kind:<7}  {state}{suffix}",
                    entry.provider.as_str()
                );
            }
            if !cfg!(target_os = "macos") {
                println!("Note: the LLM broker currently runs on macOS only.");
            }
            ExitCode::SUCCESS
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_logout(provider_name: &str, style: Style) -> ExitCode {
    let Some(provider) = pithos::llm_broker::ProviderId::parse(provider_name) else {
        narrate(
            style,
            "» ERROR:",
            &format!(
                "auth logout: unknown provider {provider_name:?} (expected one of: {})",
                pithos::llm_broker::ProviderId::names()
            ),
        );
        return ExitCode::from(2);
    };
    match pithos::llm_broker::logout_provider(provider) {
        Ok(true) => {
            narrate(
                style,
                "» auth:",
                &format!(
                    "removed {provider} from ~/.config/pithos/llm/auth.json (revoke the token on the provider if needed)"
                ),
            );
            narrate(
                style,
                "» auth:",
                &format!(
                    "Note: project volumes that used the broker still hold placeholder entries for {provider}; run `/login` inside Pi (or re-import to host) before using {provider} without host credentials."
                ),
            );
            ExitCode::SUCCESS
        }
        Ok(false) => {
            narrate(
                style,
                "» auth:",
                &format!("{provider} was not stored in ~/.config/pithos/llm/auth.json"),
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            narrate(style, "» ERROR:", &format!("auth logout: {error}"));
            ExitCode::from(1)
        }
    }
}
