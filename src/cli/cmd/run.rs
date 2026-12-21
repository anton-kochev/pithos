//! `pithos run`: ensure images, then launch Pi or a container command.

use std::env;
use std::process::ExitCode;

use pithos::browser::{BrowserMode, BrowserSelection};
use pithos::output::{Style, narrate};

use crate::cli::args::{RunMode, RunTarget};
use crate::cli::image::{ProjectInputs, ensure_image, prepare_browser_image};

/// Say which host ports the project opens past the host guard, if any.
fn narrate_host_access(style: Style, access: &pithos::config::HostAccess) {
    if access.ports.is_empty() {
        return;
    }
    let ports: Vec<String> = access.ports.iter().map(u16::to_string).collect();
    narrate(
        style,
        "» host:",
        &format!(
            "Pi may reach host ports {} (host_access in .pithos)",
            ports.join(", ")
        ),
    );
}

fn browser_ready_message(mode: BrowserMode) -> String {
    match mode {
        BrowserMode::Headless => "headless Chromium ready in a sandboxed container".into(),
        BrowserMode::Host => format!(
            "Pi drives a separate Chrome window on this Mac (profile {}); your everyday Chrome is untouched",
            pithos::browser::host_profile_display()
        ),
    }
}

/// Materialize Pi's launch argv when arguments must be appended. An empty
/// argument list returns an empty vector so Docker falls through to the image
/// `CMD`. Built from [`pithos::dockerfile::PI_LAUNCH_ARGV`] so pass-through
/// launches and the generated `CMD` cannot drift.
fn pi_argv(args: &[String]) -> Vec<String> {
    if args.is_empty() {
        return Vec::new();
    }
    pithos::dockerfile::PI_LAUNCH_ARGV
        .iter()
        .map(|s| s.to_string())
        .chain(args.iter().cloned())
        .collect()
}

/// Pick the argv `docker run` appends after the image tag.
fn effective_command(
    target: &RunTarget,
    browser: BrowserSelection,
    clone_id: Option<&str>,
) -> Vec<String> {
    match target {
        RunTarget::Pi(args) => {
            let mut tail = Vec::new();
            if browser.mode().is_some() {
                // Explicit extension options precede the opaque tail: a user's `--`
                // must not turn our option into prompt text. Materialize even bare Pi.
                tail.push("--extension".to_owned());
                tail.push(pithos::browser::command::LEGACY_EXTENSION.to_owned());
            }
            if let Some(id) = clone_id {
                if pithos::docker::clone::should_auto_name(args) {
                    tail.push("--name".to_owned());
                    tail.push(pithos::docker::clone::session_name(id));
                }
            }
            tail.extend_from_slice(args);
            pi_argv(&tail)
        }
        RunTarget::Command(cmd) => cmd.clone(),
    }
}

/// Translate a completed child `ExitStatus` into a launcher exit byte per
/// §6.3. Normal exits propagate the child's code; signal-death on Unix maps
/// to `128 + sig` (SIGINT→130, SIGTERM→143). `1` is reserved for the
/// exotic "neither code nor signal" state.
#[cfg(unix)]
fn exit_code_from_status(status: std::process::ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        return code as u8;
    }
    if let Some(sig) = status.signal() {
        return (128 + sig) as u8;
    }
    1
}

#[cfg(not(unix))]
fn exit_code_from_status(status: std::process::ExitStatus) -> u8 {
    status.code().unwrap_or(1) as u8
}

/// Refuse `--browser` combined with `egress:` in v1 so the browser cannot
/// bypass the container's egress allowlist.
fn check_browser_egress_compat(
    browser: BrowserSelection,
    egress: Option<&pithos::config::EgressConfig>,
) -> Result<(), &'static str> {
    if browser.mode().is_some() && egress.is_some() {
        return Err(
            "egress: --browser cannot be combined with egress in .pithos yet; run without --browser or remove egress",
        );
    }
    Ok(())
}

pub(crate) fn run_run(
    inputs: ProjectInputs<'_>,
    mode: RunMode,
    target: &RunTarget,
    tmux: bool,
    clone: bool,
    style: Style,
) -> ExitCode {
    let cwd = inputs.cwd;
    let egress_config = pithos::config::egress(inputs.yaml).expect("validated config");
    if let Err(msg) = check_browser_egress_compat(inputs.browser, egress_config.as_ref()) {
        narrate(style, "» ERROR:", msg);
        return ExitCode::from(2);
    }
    let egress_defaults = if egress_config.is_some() {
        pithos::config::default_egress_hosts(inputs.yaml)
    } else {
        Vec::new()
    };
    // Validate local Git source (including linked-worktree trust) before
    // building images or starting browser/host services.
    let local_clone_source = if clone {
        match pithos::docker::clone::resolve_local_source(cwd) {
            Ok(src) => Some(src),
            Err(e) => {
                narrate(style, "» ERROR:", &e.to_string());
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let ensured = match ensure_image(inputs, mode, style) {
        Ok(e) => e,
        Err(code) => return code,
    };
    let browser_image = match prepare_browser_image(inputs.browser, mode, style) {
        Ok(image) => image,
        Err(code) => return code,
    };
    // The host guard keeps Pi, and the browser it drives, off the host except
    // these ports (plus Pithos's own per-run ports for Pi).
    let host_access = pithos::config::host_access(inputs.yaml).expect("validated config");
    let github_policy = pithos::config::github(inputs.yaml).expect("validated config");
    let browser_run = match inputs.browser.mode() {
        Some(browser_mode) => {
            match pithos::browser::BrowserRun::start(
                browser_mode,
                browser_image.as_deref(),
                &ensured.tag,
                &host_access.ports,
            ) {
                Ok(run) => {
                    narrate(style, "» browser:", &browser_ready_message(browser_mode));
                    if matches!(target, RunTarget::Pi(_)) {
                        narrate(
                            style,
                            "» browser:",
                            "in Pi, use /browser to see which browser this run gives Pi",
                        );
                    }
                    Some(run)
                }
                Err(e) => {
                    narrate(style, "» ERROR:", &e.to_string());
                    return ExitCode::from(1);
                }
            }
        }
        None => None,
    };
    let session_root = match pithos::config::session_storage(inputs.yaml).expect("validated config")
    {
        pithos::config::SessionStorage::Volume => None,
        pithos::config::SessionStorage::Project => match pithos::sessions::prepare(cwd) {
            Ok(root) => Some(root),
            Err(e) => {
                narrate(style, "» ERROR:", &e.to_string());
                return ExitCode::from(1);
            }
        },
    };
    // Empty-string PITHOS_REPO would silently resolve relative to cwd on
    // join — treat it as unset.
    let pithos_repo = env::var_os("PITHOS_REPO")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    // Docker resolves bind sources after we start it. Never give it files that
    // another Pi can replace through the workspace mount, even read-only binds.
    let files =
        match pithos::docker::stage_run_files(cwd, &pithos::extensions::manifest(inputs.yaml)) {
            Ok(files) => files,
            Err(e) => {
                narrate(style, "» ERROR:", &format!("cannot stage run files: {e}"));
                return ExitCode::from(1);
            }
        };
    let extensions_manifest_path = files.path().join("extensions.list");
    let clipboard_bridge = match pithos::clipboard_bridge::ClipboardBridge::start(files.path()) {
        Ok(bridge) => Some(bridge),
        Err(e) => {
            narrate(
                style,
                "» clipboard:",
                &format!("host clipboard bridge unavailable: {e}"),
            );
            None
        }
    };
    let clipboard_url = clipboard_bridge
        .as_ref()
        .map(pithos::clipboard_bridge::ClipboardBridge::container_url);
    narrate_host_access(style, &host_access);
    let host_ports: Vec<u16> = host_access
        .ports
        .iter()
        .copied()
        .chain(clipboard_bridge.as_ref().map(|bridge| bridge.port()))
        .collect();

    // Create and initialize the per-run clone volume right before container
    // launch (after image, browser, session, and bridge setup succeed) so there
    // are no early-return cleanup paths and minimal unattached-volume time.
    let active_clone = if let Some(local_src) = &local_clone_source {
        let id = match pithos::docker::clone::generate_clone_id() {
            Ok(id) => id,
            Err(e) => {
                narrate(style, "» ERROR:", &format!("clone: {e}"));
                return ExitCode::from(1);
            }
        };
        let workdir = match pithos::docker::workspace::target(&local_src.checkout) {
            Ok(path) => path,
            Err(e) => {
                narrate(style, "» ERROR:", &e.to_string());
                return ExitCode::from(2);
            }
        };
        let source = local_src.as_source();
        match pithos::docker::clone::create_and_init_clone(
            &ensured.tag,
            &ensured.project,
            &id,
            &source,
            workdir,
        ) {
            Ok((volume, branch, base_sha, lease_dir)) => {
                for line in pithos::docker::clone::startup_warning(&base_sha, &branch) {
                    narrate(style, "» clone:", &line);
                }
                Some((id, volume, workdir.to_owned(), base_sha, lease_dir))
            }
            Err(e) => {
                narrate(style, "» ERROR:", &e.to_string());
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    let clone_id = active_clone.as_ref().map(|(id, ..)| id.as_str());
    let command = effective_command(target, inputs.browser, clone_id);

    // When --tmux is set, run the effective command inside a named tmux
    // session so a second terminal can attach and co-drive it. The wrapper
    // must pass a concrete command, so an empty command is materialized to the
    // Pi launch argv inside `tmux_wrap`.
    let wrapped;
    let effective_cmd: &[String] = if tmux {
        let attach_name = browser_run
            .as_ref()
            .map(|run| run.dev_name())
            .unwrap_or_else(|| match clone_id {
                Some(id) => pithos::docker::clone::container_name(&ensured.project, id),
                None => format!("pithos-{}-{}", ensured.project, std::process::id()),
            });
        narrate(
            style,
            "» tmux:",
            &format!(
                "observe from another terminal: docker exec -it {attach_name} tmux attach -t pithos"
            ),
        );
        wrapped = pithos::docker::tmux_wrap(&command);
        &wrapped
    } else {
        &command
    };

    let clone_mount = active_clone
        .as_ref()
        .map(|(id, volume, ..)| pithos::docker::clone::CloneMount { id, volume });
    let request = pithos::docker::RunRequest {
        image_tag: &ensured.tag,
        project: &ensured.project,
        workspace: cwd,
        session_root: session_root.as_deref(),
        pithos_repo: pithos_repo.as_deref(),
        extensions_manifest: Some(&extensions_manifest_path),
        environment: pithos::docker::RunEnvironment {
            host_ports: &host_ports,
            clipboard_url: clipboard_url.as_deref(),
            clipboard_shim: clipboard_bridge.as_ref().map(|bridge| bridge.shim_path()),
            browser: browser_run.as_ref(),
            github_push_branches: Some(&github_policy.push_branches),
            egress: egress_config.as_ref(),
            egress_defaults: &egress_defaults,
        },
        clone: clone_mount,
        command: effective_cmd,
    };
    let result = match target {
        RunTarget::Pi(tail) => pithos::docker::run_pi_request(request, tail),
        RunTarget::Command(_) => pithos::docker::run_request(request),
    };
    // Tear down browser containers (which may still hold the clone volume on
    // sidecar failure), clipboard bridge, and per-run files before exporting
    // and removing the clone volume.
    drop((browser_run, clipboard_bridge, files));

    let missing_clone_volume = matches!(&result, Err(pithos::docker::RunError::Clone(_)));
    let exit_code = match result {
        Ok(status) => ExitCode::from(exit_code_from_status(status)),
        Err(e) => {
            narrate(style, "» ERROR:", &e.to_string());
            ExitCode::from(1)
        }
    };
    if let Some((id, volume, workdir, base_sha, lease_dir)) = active_clone {
        if missing_clone_volume {
            pithos::docker::clone::remove_lease_and_empty_dir(&lease_dir);
            return exit_code;
        }
        match pithos::docker::clone::export_clone_volume(
            &ensured.tag,
            &volume,
            &ensured.project,
            &id,
            &workdir,
            &base_sha,
        ) {
            Ok(export) => {
                for line in pithos::docker::clone::format_export_instructions(&export) {
                    narrate(style, "» clone:", &line);
                }
                match pithos::docker::clone::remove_volume(&volume) {
                    Ok(()) => pithos::docker::clone::remove_lease_and_empty_dir(&lease_dir),
                    Err(e) => {
                        narrate(
                            style,
                            "» clone:",
                            &format!("exported, but could not remove volume {volume}: {e}"),
                        );
                    }
                }
            }
            Err(e) => {
                narrate(
                    style,
                    "» ERROR:",
                    &format!("{e}; keeping clone volume {volume} so no work is lost"),
                );
                return ExitCode::from(1);
            }
        }
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::args;

    #[cfg(unix)]
    #[test]
    fn exit_code_from_status_propagates_normal_exit_code() {
        use std::os::unix::process::ExitStatusExt;
        let s = std::process::ExitStatus::from_raw(7 << 8);
        assert_eq!(exit_code_from_status(s), 7);
    }

    #[cfg(unix)]
    #[test]
    fn exit_code_from_status_maps_sigint_to_130() {
        use std::os::unix::process::ExitStatusExt;
        let s = std::process::ExitStatus::from_raw(2); // SIGINT
        assert_eq!(exit_code_from_status(s), 130);
    }

    #[cfg(unix)]
    #[test]
    fn exit_code_from_status_maps_sigterm_to_143() {
        use std::os::unix::process::ExitStatusExt;
        let s = std::process::ExitStatus::from_raw(15); // SIGTERM
        assert_eq!(exit_code_from_status(s), 143);
    }

    #[test]
    fn browser_pi_command_loads_extension_before_opaque_tail_and_tmux() {
        for mode in [BrowserMode::Headless, BrowserMode::Host] {
            for tail in [
                args(&[]),
                args(&["--continue", "--no-extensions", "--no-skills"]),
                args(&["-ne", "--", "--extension", "this is prompt text"]),
            ] {
                let target = RunTarget::Pi(tail.clone());
                let command = effective_command(&target, BrowserSelection::Enabled(mode), None);
                let mut expected: Vec<String> = pithos::dockerfile::PI_LAUNCH_ARGV
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                expected.extend(args(&[
                    "--extension",
                    pithos::browser::command::LEGACY_EXTENSION,
                ]));
                expected.extend(tail);
                assert_eq!(command, expected);
                let wrapped = pithos::docker::tmux_wrap(&command);
                assert_eq!(&wrapped[5..], expected);
            }
        }
    }

    #[test]
    fn browser_does_not_change_explicit_container_commands() {
        let target = RunTarget::Command(args(&["bash", "-lc", "echo hi"]));
        assert_eq!(
            effective_command(&target, BrowserSelection::Enabled(BrowserMode::Host), None),
            args(&["bash", "-lc", "echo hi"])
        );
    }

    #[test]
    fn pi_argv_empty_falls_through_to_image_cmd() {
        assert!(pi_argv(&[]).is_empty());
    }

    #[test]
    fn pi_argv_prepends_image_launch_argv_and_preserves_arguments() {
        let pi_args = vec![
            "--fork".to_string(),
            "01a0335e".to_string(),
            "Continue from here".to_string(),
        ];

        let argv = pi_argv(&pi_args);

        let launch = pithos::dockerfile::PI_LAUNCH_ARGV;
        assert_eq!(&argv[..launch.len()], &launch[..]);
        assert_eq!(&argv[launch.len()..], pi_args.as_slice());
    }

    #[test]
    fn effective_command_materializes_pi_target() {
        let target = RunTarget::Pi(vec!["--continue".to_string()]);

        let command = effective_command(&target, BrowserSelection::Disabled, None);

        assert_eq!(command.last().unwrap(), "--continue");
        assert_eq!(
            &command[..pithos::dockerfile::PI_LAUNCH_ARGV.len()],
            &pithos::dockerfile::PI_LAUNCH_ARGV[..]
        );
    }

    #[test]
    fn effective_command_preserves_explicit_command() {
        let target = RunTarget::Command(vec![
            "bash".to_string(),
            "-lc".to_string(),
            "echo hi".to_string(),
        ]);

        assert_eq!(
            effective_command(&target, BrowserSelection::Disabled, None),
            vec!["bash".to_string(), "-lc".to_string(), "echo hi".to_string(),]
        );
    }

    #[test]
    fn pi_arguments_survive_tmux_wrapper() {
        let target = RunTarget::Pi(vec!["--fork".to_string(), "01a0335e".to_string()]);
        let command = effective_command(&target, BrowserSelection::Disabled, None);

        let wrapped = pithos::docker::tmux_wrap(&command);

        assert_eq!(&wrapped[wrapped.len() - 2..], &["--fork", "01a0335e"]);
    }

    #[test]
    fn clone_pi_command_auto_names_new_sessions_before_opaque_tail() {
        let target = RunTarget::Pi(args(&["--model", "gpt-5", "--", "--name", "prompt"]));
        let command = effective_command(&target, BrowserSelection::Disabled, Some("a7f3c91b"));
        assert!(
            command
                .windows(2)
                .any(|w| w == ["--name", "clone-a7f3c91b"]),
            "missing auto-name in {command:?}"
        );
        let name_pos = command.iter().position(|a| a == "--name").unwrap();
        let model_pos = command.iter().position(|a| a == "--model").unwrap();
        assert!(name_pos < model_pos);

        // Skips auto-naming when user passes --continue, --resume, --name, etc.
        for tail in [
            args(&["--continue"]),
            args(&["--resume"]),
            args(&["--name", "my-run"]),
            args(&["--help"]),
        ] {
            let cmd = effective_command(
                &RunTarget::Pi(tail),
                BrowserSelection::Disabled,
                Some("a7f3c91b"),
            );
            assert!(
                !cmd.iter().any(|a| a == "clone-a7f3c91b"),
                "unexpected auto-name in {cmd:?}"
            );
        }
    }

    #[test]
    fn browser_combined_with_egress_is_refused() {
        let egress = pithos::config::EgressConfig::default();
        assert!(check_browser_egress_compat(BrowserSelection::Disabled, Some(&egress)).is_ok());
        assert!(
            check_browser_egress_compat(BrowserSelection::Enabled(BrowserMode::Headless), None)
                .is_ok()
        );
        for mode in [BrowserMode::Headless, BrowserMode::Host] {
            let err = check_browser_egress_compat(BrowserSelection::Enabled(mode), Some(&egress))
                .unwrap_err();
            assert!(err.contains("--browser"), "{err}");
            assert!(err.contains("egress"), "{err}");
        }
    }
}
