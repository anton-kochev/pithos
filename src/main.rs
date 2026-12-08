use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use saphyr::YamlOwned;

use pithos::broker::grant::{Action, HostGrant};
use pithos::browser::{BrowserMode, BrowserSelection};
use pithos::output::{Style, narrate};

#[derive(Debug, PartialEq, Eq)]
enum RejectKind {
    Subcommand,
    Flag,
    /// A recognized flag used wrongly — a missing value, or a combination the
    /// CLI does not accept. Carries a full sentence, so it narrates without
    /// the "unknown flag:" prefix that would misdescribe it.
    Usage,
}

/// Execution mode for the `run` (and internally for `build`) pipeline.
///
/// Encodes the `--rebuild` / `--no-build` flags as a closed enum rather
/// than two correlated bools, so the parser-precluded combo is
/// unrepresentable by construction instead of by convention.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum RunMode {
    Default,
    Rebuild,
    NoBuild,
}

/// What `pithos run` launches after preparing the container.
///
/// Pi arguments stay opaque to pithos. This lets the Pi version inside the
/// image define its own CLI (including extension-provided flags) without the
/// launcher having to duplicate and continually update Pi's parser.
#[derive(Debug, PartialEq, Eq, Clone)]
enum RunTarget {
    /// Launch the image's Pi command with these arguments. An empty vector
    /// falls through to the image `CMD`; a non-empty one is materialized from
    /// `PI_LAUNCH_ARGV` before the arguments are appended.
    Pi(Vec<String>),
    /// Replace the image `CMD` with an explicit container command.
    Command(Vec<String>),
}

// Short usage line for fail-fast reject paths. `pithos help` prints the full usage.
const USAGE: &str = "usage: pithos [run | build | info | sessions | worktree | clean | rebuild-base | help | version] [options]";

// Never reflect a broker flag's untrusted value in host usage diagnostics.
const BROKER_USAGE: &str =
    "--broker requires exactly one --broker=status or --broker=workspace in the run option prefix";
const BROKER_ONLY: &str = "--broker launches only managed Pi; it cannot be combined with --tmux, --rebuild, --no-build, Pi arguments or a container command";

// Content written when the user accepts the prompt to create a missing `.pithos`.
// Mirrors the example in the prompt narration; validates cleanly through `pithos::config::load`.
const MINIMAL_PITHOS: &str = "toolchains: {}\n";

#[derive(Debug, PartialEq, Eq)]
enum Subcommand {
    Build {
        browser: BrowserSelection,
        rebuild: bool,
    },
    Run {
        browser: BrowserSelection,
        mode: RunMode,
        target: RunTarget,
        tmux: bool,
        grant: Option<HostGrant>,
    },
    Info,
    SessionsMigrate {
        merge: bool,
    },
    WorktreeTrust {
        trust: bool,
    },
    Clean {
        all: bool,
    },
    RebuildBase,
    Help,
    Version,
    Reject {
        kind: RejectKind,
        value: String,
    },
}

impl Subcommand {
    fn from_args(args: &[String]) -> Self {
        match args.get(1).map(String::as_str) {
            // Bare `pithos` = `pithos run`: matches common-invocation muscle memory.
            None => Self::parse_run(&[]),
            Some("run") => Self::parse_run(&args[2..]),
            // A leading flag implies `run` too. Pithos consumes its own option
            // prefix; the first other option starts the opaque Pi argument tail.
            Some(s) if s.starts_with('-') => Self::parse_run(&args[1..]),
            Some("build") => {
                let mut rebuild = false;
                let mut browser = BrowserSelection::Disabled;
                for arg in args.iter().skip(2) {
                    match arg.as_str() {
                        "--rebuild" => rebuild = true,
                        s if s == "--browser" || s.starts_with("--browser=") => {
                            match select_browser(s, browser) {
                                Ok(selected) => browser = selected,
                                Err(message) => {
                                    return Self::Reject {
                                        kind: RejectKind::Usage,
                                        value: message.into(),
                                    };
                                }
                            }
                        }
                        other => {
                            return Self::Reject {
                                kind: RejectKind::Flag,
                                value: other.to_string(),
                            };
                        }
                    }
                }
                Self::Build { rebuild, browser }
            }
            Some("help") => match args.get(2) {
                None => Self::Help,
                Some(extra) => Self::Reject {
                    kind: RejectKind::Flag,
                    value: extra.clone(),
                },
            },
            Some("version") => match args.get(2) {
                None => Self::Version,
                Some(extra) => Self::Reject {
                    kind: RejectKind::Flag,
                    value: extra.clone(),
                },
            },
            Some("info") => match args.get(2) {
                None => Self::Info,
                Some(extra) => Self::Reject {
                    kind: RejectKind::Flag,
                    value: extra.clone(),
                },
            },
            Some("sessions") => {
                if args.get(2).map(String::as_str) != Some("migrate") {
                    return Self::Reject {
                        kind: RejectKind::Usage,
                        value: "usage: pithos sessions migrate [--merge]".into(),
                    };
                }
                let mut merge = false;
                for arg in &args[3..] {
                    if arg == "--merge" {
                        merge = true;
                    } else {
                        return Self::Reject {
                            kind: RejectKind::Flag,
                            value: arg.clone(),
                        };
                    }
                }
                Self::SessionsMigrate { merge }
            }
            Some("worktree") => match &args[2..] {
                [verb] if verb == "trust" || verb == "untrust" => Self::WorktreeTrust {
                    trust: verb == "trust",
                },
                _ => Self::Reject {
                    kind: RejectKind::Usage,
                    value: "usage: pithos worktree trust | untrust".into(),
                },
            },
            Some("clean") => {
                let mut all = false;
                for arg in args.iter().skip(2) {
                    match arg.as_str() {
                        "--all" => all = true,
                        other => {
                            return Self::Reject {
                                kind: RejectKind::Flag,
                                value: other.to_string(),
                            };
                        }
                    }
                }
                Self::Clean { all }
            }
            Some("rebuild-base") => match args.get(2) {
                None => Self::RebuildBase,
                Some(extra) => Self::Reject {
                    kind: RejectKind::Flag,
                    value: extra.clone(),
                },
            },
            Some(other) => Self::Reject {
                kind: RejectKind::Subcommand,
                value: other.to_string(),
            },
        }
    }

    /// Parse the argument tail of a `run` invocation: everything after
    /// `pithos run`, or after `pithos` itself when a leading flag implies the
    /// subcommand.
    ///
    /// Pithos options form a prefix. The first option pithos does not own starts
    /// an opaque Pi argument tail, which is forwarded verbatim. `--pi` can be
    /// used to start that tail explicitly (including with positional arguments).
    /// A positional or `--` before a Pi tail retains the existing explicit
    /// container-command behavior.
    fn parse_run(rest: &[String]) -> Self {
        let mut browser = BrowserSelection::Disabled;
        let mut mode = RunMode::Default;
        let mut target = RunTarget::Pi(Vec::new());
        let mut tmux = false;
        let mut grant = None;
        let mut i = 0;
        while i < rest.len() {
            match rest[i].as_str() {
                "--pi" => {
                    target = RunTarget::Pi(rest[i + 1..].to_vec());
                    break;
                }
                "--" => {
                    if i + 1 < rest.len() {
                        target = RunTarget::Command(rest[i + 1..].to_vec());
                    }
                    break;
                }
                // Status alone cannot launch Pi: approve one managed Pi run.
                "--broker=status" if grant.is_none() => grant = Some(HostGrant::managed_pi_run()),
                "--broker=workspace" if grant.is_none() => grant = Some(HostGrant::workspace()),
                s if s == "--broker" || s.starts_with("--broker=") => {
                    return Self::Reject {
                        kind: RejectKind::Usage,
                        value: BROKER_USAGE.into(),
                    };
                }
                s if s == "--browser" || s.starts_with("--browser=") => {
                    match select_browser(s, browser) {
                        Ok(selected) => browser = selected,
                        Err(message) => {
                            return Self::Reject {
                                kind: RejectKind::Usage,
                                value: message.into(),
                            };
                        }
                    }
                }
                "--tmux" => tmux = true,
                "--rebuild" => match mode {
                    RunMode::NoBuild => {
                        return Self::Reject {
                            kind: RejectKind::Usage,
                            value: "--rebuild and --no-build are mutually exclusive".to_string(),
                        };
                    }
                    RunMode::Default | RunMode::Rebuild => mode = RunMode::Rebuild,
                },
                "--no-build" => match mode {
                    RunMode::Rebuild => {
                        return Self::Reject {
                            kind: RejectKind::Usage,
                            value: "--rebuild and --no-build are mutually exclusive".to_string(),
                        };
                    }
                    RunMode::Default | RunMode::NoBuild => mode = RunMode::NoBuild,
                },
                s if s.starts_with('-') => {
                    target = RunTarget::Pi(rest[i..].to_vec());
                    break;
                }
                _ => {
                    target = RunTarget::Command(rest[i..].to_vec());
                    break;
                }
            }
            i += 1;
        }
        let bare_pi = matches!(&target, RunTarget::Pi(tail) if tail.is_empty());
        if grant.is_some() && (tmux || mode != RunMode::Default || !bare_pi) {
            return Self::Reject {
                kind: RejectKind::Usage,
                value: BROKER_ONLY.into(),
            };
        }
        Self::Run {
            browser,
            mode,
            target,
            tmux,
            grant,
        }
    }

    fn requires_daemon(&self) -> bool {
        matches!(
            self,
            Self::Build { .. }
                | Self::Run { .. }
                | Self::Clean { .. }
                | Self::RebuildBase
                | Self::SessionsMigrate { .. }
        )
    }

    fn writes_dockerfile(&self) -> bool {
        matches!(self, Self::Build { .. } | Self::Run { .. })
    }
}

/// Called only inside the Pithos-owned prefix, never on an opaque tail.
fn select_browser(flag: &str, current: BrowserSelection) -> Result<BrowserSelection, &'static str> {
    if current != BrowserSelection::Disabled {
        return Err("select --browser only once per invocation");
    }
    let mode = match flag {
        "--browser" | "--browser=headless" => BrowserMode::Headless,
        "--browser=host" if cfg!(target_os = "macos") => BrowserMode::Host,
        "--browser=host" => {
            return Err("--browser=host requires macOS with Docker Desktop");
        }
        "--browser=interactive" => {
            return Err(
                "--browser=interactive was removed; use --browser=host to watch Pi drive a Chrome window on this Mac, or --browser for headless",
            );
        }
        _ => {
            return Err("--browser accepts only --browser, --browser=headless or --browser=host");
        }
    };
    Ok(BrowserSelection::Enabled(mode))
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let subcommand = Subcommand::from_args(&args);
    // Broker runs own their signals and resources; they never enter the
    // legacy launch path, its signal handlers or its Dockerfile emission.
    let subcommand = match subcommand {
        Subcommand::Run {
            grant: Some(grant),
            browser,
            ..
        } => return run_broker(grant, browser, Style::detect()),
        other => other,
    };
    if pithos::browser::install_signal_handlers().is_err() {
        eprintln!("pithos: cannot install signal cleanup handlers");
        return ExitCode::from(1);
    }
    let result = launch(subcommand);
    pithos::browser::signal_exit()
        .map(ExitCode::from)
        .unwrap_or(result)
}

fn postgres_requested(yaml: &YamlOwned) -> bool {
    matches!(pithos::config::postgres_config(yaml), Ok(Some(_)))
}

fn refuse_postgres(style: Style) -> ExitCode {
    narrate(
        style,
        "» ERROR:",
        ".pithos postgres: needs `pithos --broker=workspace`",
    );
    ExitCode::from(2)
}

/// One managed Pi run under an explicit host grant. The coordinator owns
/// Docker selection, images, the broker and cleanup; this only reports.
#[cfg(any(target_os = "linux", target_os = "macos"))]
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

fn run_broker(grant: HostGrant, browser: BrowserSelection, style: Style) -> ExitCode {
    use pithos::broker::{
        host::HostInputs,
        runtime::{RuntimePoll, StartStep},
    };
    use std::time::Duration;

    let cwd = match env::current_dir() {
        Ok(p) => p,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("cannot read cwd: {e}"));
            return ExitCode::from(1);
        }
    };
    // No prompt: a broker run never writes project files on the host's behalf.
    let pithos_bytes = match read_project_file(&cwd.join(".pithos")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            narrate(
                style,
                "» ERROR:",
                ".pithos not found; --broker needs an existing project config",
            );
            return ExitCode::from(2);
        }
        Err(e) => {
            narrate(style, "» ERROR:", &format!("cannot read .pithos: {e}"));
            return ExitCode::from(1);
        }
    };
    match pithos::config::load(&pithos_bytes) {
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{e}"));
            return ExitCode::from(2);
        }
        // Only the workspace grant may start service containers.
        Ok(yaml) if postgres_requested(&yaml) && !grant.permits(Action::Build) => {
            return refuse_postgres(style);
        }
        Ok(yaml) => {
            narrate_host_access(
                style,
                &pithos::config::host_access(&yaml).unwrap_or_default(),
            );
        }
    }
    let fail = |error: &dyn std::fmt::Display| {
        narrate(style, "» ERROR:", &format!("broker: {error}"));
        ExitCode::from(1)
    };
    // Preparation and start each consume one approval; reissue the same one.
    let reissued = if grant.permits(Action::Build) {
        HostGrant::workspace()
    } else {
        HostGrant::managed_pi_run()
    };
    let inputs = match HostInputs::prepare(reissued, cwd, pithos_bytes) {
        Ok(inputs) => inputs,
        Err(e) => return fail(&e),
    };
    // Announce each step: an image build or home checks can take a while.
    let inputs = inputs.with_browser(browser).with_progress(move |step| {
        let message = match step {
            StartStep::PiImage => {
                "preparing the Pi image (the first run after a config change can take minutes) ..."
            }
            StartStep::BrowserImage => "preparing the browser image ...",
            StartStep::PostgresImage => "preparing the Postgres image (pulled if missing) ...",
            StartStep::ClearedHomeLock => {
                "cleared a leftover home lock from an earlier run (nothing was using the volume)"
            }
            StartStep::Home => "checking the Pi home volume ...",
            StartStep::Network => "creating the run network ...",
            StartStep::Postgres => "starting Postgres ...",
            StartStep::Browser => "starting the browser ...",
            StartStep::Pi => "starting Pi ...",
        };
        narrate(style, "» broker:", message);
    });
    let mut coordinator = match inputs.start(grant) {
        Ok(coordinator) => coordinator,
        Err(mut failure) => {
            let code = fail(&failure.error);
            let settled = loop {
                match failure.poll_cleanup() {
                    RuntimePoll::Running => std::thread::sleep(Duration::from_millis(20)),
                    other => break other,
                }
            };
            if settled != RuntimePoll::Complete {
                narrate(
                    style,
                    "» ERROR:",
                    "broker: cleanup did not complete; managed resources may need recovery",
                );
            }
            return code;
        }
    };
    if let Some(mode) = browser.mode() {
        narrate(style, "» browser:", &browser_ready_message(mode));
        narrate(
            style,
            "» browser:",
            "in Pi, use /browser to see which browser this run gives Pi",
        );
    }
    let settled = coordinator.run_until_terminal(Duration::from_millis(20));
    let _ = coordinator.close_signals();
    match coordinator.terminal_exit_code() {
        Some(code) => ExitCode::from(code),
        None => {
            narrate(
                style,
                "» ERROR:",
                &format!("broker: run ended as {settled:?}; managed resources may need recovery"),
            );
            ExitCode::from(1)
        }
    }
}

fn launch(subcommand: Subcommand) -> ExitCode {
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

    if let Subcommand::WorktreeTrust { trust } = &subcommand {
        return run_worktree_trust(*trust, style);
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
    // The database is a broker-owned container; legacy runs never start one.
    if matches!(subcommand, Subcommand::Run { .. }) && postgres_requested(&yaml) {
        return refuse_postgres(style);
    }
    // Only a broker run has a private env file to carry these.
    if matches!(subcommand, Subcommand::Run { .. })
        && matches!(pithos::config::env_config(&yaml), Ok(Some(_)))
    {
        narrate(
            style,
            "» ERROR:",
            ".pithos env: needs `pithos --broker=status` or `--broker=workspace`",
        );
        return ExitCode::from(2);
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
            mode, target, tmux, ..
        } => run_run(inputs, mode, &target, tmux, style),
        Subcommand::Info => run_info(&cwd, &yaml, &pithos_bytes, &dockerfile_content, style),
        Subcommand::SessionsMigrate { merge } => match pithos::sessions::migrate(&cwd, merge) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                narrate(style, "» ERROR:", &e.to_string());
                ExitCode::from(1)
            }
        },
        Subcommand::Clean { .. } | Subcommand::RebuildBase | Subcommand::WorktreeTrust { .. } => {
            unreachable!("handled by short-circuit above")
        }
        Subcommand::Help | Subcommand::Version => {
            unreachable!("handled by fail-fast guard above")
        }
        Subcommand::Reject { .. } => unreachable!("handled by fail-fast guard above"),
    }
}

fn run_worktree_trust(trust: bool, style: Style) -> ExitCode {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::io::IsTerminal;
        let result = (|| -> io::Result<()> {
            let cwd = env::current_dir()?.canonicalize()?;
            if !trust {
                let removed = pithos::worktree_trust::revoke(&cwd)?;
                narrate(
                    style,
                    "» worktree:",
                    if removed {
                        "Permission revoked for future launches. Existing containers keep their mounts until removed."
                    } else {
                        "No matching saved permission. Existing containers, if any, are unaffected."
                    },
                );
                return Ok(());
            }
            if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                return Err(io::Error::other(
                    "worktree trust requires an interactive host terminal",
                ));
            }
            let approval = pithos::worktree_trust::prepare_grant(&cwd)?;
            narrate(
                style,
                "» worktree:",
                &format!("Primary repository: {:?}", approval.primary()),
            );
            narrate(
                style,
                "» worktree:",
                &format!("Writable Git directory: {:?}", approval.common()),
            );
            narrate(
                style,
                "»",
                "All current and future registered worktrees may receive this writable mount. Processes in those Pi sessions can change shared branches, hooks and config outside /commit.",
            );
            if !prompt_confirm(
                "Trust this repository for linked-worktree Git access? [y/N]:",
                style,
            ) {
                return Err(io::Error::other("worktree trust cancelled"));
            }
            approval.grant()?;
            narrate(
                style,
                "» worktree:",
                "Permission saved. Linked-worktree launch support is not enabled in this build.",
            );
            Ok(())
        })();
        if let Err(e) = result {
            narrate(style, "» ERROR:", &format!("worktree: {e}"));
            return ExitCode::from(1);
        }
        ExitCode::SUCCESS
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = trust;
        narrate(style, "» ERROR:", "worktree trust requires Linux or macOS");
        ExitCode::from(2)
    }
}

fn read_pithos(cwd: &Path, style: Style) -> Result<Vec<u8>, ExitCode> {
    let path = cwd.join(".pithos");
    match read_project_file(&path) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            narrate(style, "» ERROR:", ".pithos not found");
            narrate(
                style,
                "»",
                "Create a minimal .pithos here? It will contain:",
            );
            narrate(style, "»", "");
            narrate(style, "»", "  toolchains: {}");
            narrate(style, "»", "");
            if prompt_confirm_default_yes("Create .pithos? [Y/n]:", style) {
                match create_minimal_pithos(&path) {
                    Ok(()) => {
                        narrate(style, "»", &format!("Created {}.", path.display()));
                        Ok(MINIMAL_PITHOS.as_bytes().to_vec())
                    }
                    Err(e) => {
                        narrate(
                            style,
                            "» ERROR:",
                            &format!("cannot write {}: {e}", path.display()),
                        );
                        Err(ExitCode::from(1))
                    }
                }
            } else {
                narrate(style, "»", "aborted; .pithos not created.");
                Err(ExitCode::from(2))
            }
        }
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{}: {e}", path.display()));
            Err(ExitCode::from(1))
        }
    }
}

fn create_minimal_pithos(path: &Path) -> io::Result<()> {
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(MINIMAL_PITHOS.as_bytes())
}

fn read_project_file(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other(
                "expected a .pithos file with no hard links",
            ));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other("expected a regular .pithos file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_dockerfile(path: &Path, content: &str, style: Style) -> Result<(), ExitCode> {
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot create {}: {e}", parent.display()),
            );
            return Err(ExitCode::from(1));
        }
    }
    if let Err(e) = write_generated_file(path, content) {
        narrate(
            style,
            "» ERROR:",
            &format!("cannot write {}: {e}", path.display()),
        );
        return Err(ExitCode::from(1));
    }
    Ok(())
}

#[cfg(unix)]
fn write_generated_file(path: &Path, content: &str) -> io::Result<()> {
    use std::{
        ffi::CString,
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    // The project can edit .pithos.d. Pin the directory and refuse links so
    // regenerating its artifacts cannot overwrite a file outside the mount.
    let parent = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path.parent().expect("generated file has a parent"))?;
    let name = CString::new(
        path.file_name()
            .expect("generated file has a name")
            .as_encoded_bytes(),
    )?;
    // SAFETY: live directory descriptor and NUL-terminated name. A successful
    // openat returns a new, exclusively owned descriptor.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o666 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat transferred ownership of this descriptor.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other(
            "expected a regular file with no hard links",
        ));
    }
    file.set_len(0)?;
    file.write_all(content.as_bytes())
}

#[cfg(not(unix))]
fn write_generated_file(path: &Path, content: &str) -> io::Result<()> {
    fs::write(path, content)
}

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

fn browser_ready_message(mode: BrowserMode) -> String {
    match mode {
        BrowserMode::Headless => "headless Chromium ready in a sandboxed container".into(),
        BrowserMode::Host => format!(
            "Pi drives a separate Chrome window on this Mac (profile {}); your everyday Chrome is untouched",
            pithos::browser::host_profile_display()
        ),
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
fn effective_command(target: &RunTarget, browser: BrowserSelection) -> Vec<String> {
    match target {
        RunTarget::Pi(args) if browser.mode().is_some() => {
            // Explicit extension options precede the opaque tail: a user's `--`
            // must not turn our option into prompt text. Materialize even bare Pi.
            let mut tail = vec![
                "--extension".to_owned(),
                pithos::browser::command::LEGACY_EXTENSION.to_owned(),
            ];
            tail.extend_from_slice(args);
            pi_argv(&tail)
        }
        RunTarget::Pi(args) => pi_argv(args),
        RunTarget::Command(cmd) => cmd.clone(),
    }
}

fn version_text() -> String {
    format!("pithos {}", env!("CARGO_PKG_VERSION"))
}

fn help_text() -> String {
    format!(
        "pithos {} — declarative Docker development containers\n\
         \n\
         usage: pithos [run] [PITHOS_OPTIONS] [PI_OPTIONS...]\n\
                pithos run [PITHOS_OPTIONS] [--] <cmd...>\n\
         \n\
         Commands:\n  \
           run [cmd...]   Build-if-needed, then launch Pi or an explicit command\n  \
           build          Build the image without launching\n  \
           info           Print project config, fingerprint, and image status\n  \
           sessions migrate [--merge]  Copy legacy volume sessions to the project\n  \
           worktree trust | untrust    Approve or revoke linked-worktree Git access from the primary checkout\n  \
           clean          Remove dangling pithos images (or all with --all)\n  \
           rebuild-base   Build Dockerfile.base into local :base for dev iteration\n  \
           help           Print this help\n  \
           version        Print the pithos version\n\
         \n\
         Options:\n  \
           run:    --rebuild, --no-build, --tmux, --browser[=headless|host], --pi <args...>, -- <cmd...>\n  \
                   --broker=status     Managed Pi with a read-only broker status endpoint\n    \
                   --broker=workspace  Managed Pi that can also build, run and stop project apps\n    \
                     Both launch only Pi: no --tmux, --rebuild, --no-build or arguments.\n  \
           build:  --rebuild, --browser[=headless|host]\n  \
                   Browser is invocation-scoped and default-disabled. --browser selects headless\n  \
                   (sandboxed Chromium); --browser=host drives a dedicated Chrome on this Mac.\n  \
                   Build prepares client/sidecar images only; it starts no browser or services.\n  \
                   info assesses the browser-disabled image; it accepts no browser flags.\n\
         \n\
         Pi arguments:\n  \
           Any other leading option starts an opaque argument tail that is forwarded\n  \
           verbatim to Pi. Put pithos options first. Use --pi to forward a tail\n  \
           beginning with a positional, --, or a pithos option name. Examples:\n    \
             pithos --session 01a0335e\n    \
             pithos --fork 01a0335e\n    \
             pithos --provider openai --model gpt-4o -p \"Review this\"\n    \
             pithos --pi \"Start with this prompt\"\n\
         \n\
         Config (.pithos):\n  \
           sessions.storage: project (default) or volume (legacy compatibility)\n  \
           Toolchains use the flat form — a quoted numeric version per name; nested\n  \
           `version:` keys are not supported. Prefer N.N.N exact pins; Node also\n  \
           accepts N or N.N and resolves the newest matching release:\n    \
             toolchains:\n      \
               dotnet: \"10.0.0\"\n      \
               node: \"22.14.0\"\n      \
               rust: \"1.85.0\"\n\
         \n\
         All narration is written to stderr; stdout is reserved for container output and\n\
         for `pithos help` / `pithos version`.",
        env!("CARGO_PKG_VERSION")
    )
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

/// The project inputs `main` resolves once, before dispatch, and every
/// image-producing subcommand threads through unchanged. Grouped because they
/// only ever travel as a set: `run_build` forwards all five verbatim, and
/// `run_run` reads just `cwd` itself while passing the rest straight on.
#[derive(Clone, Copy)]
struct ProjectInputs<'a> {
    browser: BrowserSelection,
    cwd: &'a Path,
    yaml: &'a YamlOwned,
    pithos_bytes: &'a [u8],
    dockerfile_content: &'a str,
}

struct EnsuredImage {
    // All runs freeze the immutable ID, never the mutable project tag.
    tag: String,
    project: String,
}

/// Ensure `pithos:<project>` exists locally; build it if the fingerprint
/// cache misses or `--rebuild` is set. On `Err(ExitCode)`, diagnostic
/// output has already been narrated via `narrate(style, "» ERROR:", ...)`
/// — callers should just propagate the code, not re-narrate.
fn ensure_image(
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

fn run_build(inputs: ProjectInputs<'_>, rebuild: bool, style: Style) -> ExitCode {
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

fn prepare_browser_image(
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

fn run_run(
    inputs: ProjectInputs<'_>,
    mode: RunMode,
    target: &RunTarget,
    tmux: bool,
    style: Style,
) -> ExitCode {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _transition =
        match pithos::worktree_trust::transition::TransitionGate::enter_inactive_launch().and_then(
            |gate| {
                gate.protect_bind_sources([inputs.cwd])?;
                Ok(gate)
            },
        ) {
            Ok(gate) => gate,
            Err(error) => {
                narrate(style, "» ERROR:", &format!("worktree admission: {error}"));
                return ExitCode::from(1);
            }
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
    let cwd = inputs.cwd;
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

    let command = effective_command(target, inputs.browser);

    // When --tmux is set, run the effective command inside a named tmux
    // session so a second terminal can attach and co-drive it. The wrapper
    // must pass a concrete command, so an empty command is materialized to the
    // Pi launch argv inside `tmux_wrap`.
    let wrapped;
    let effective_cmd: &[String] = if tmux {
        narrate(
            style,
            "» tmux:",
            &format!(
                "observe from another terminal: docker exec -it {} tmux attach -t pithos",
                browser_run
                    .as_ref()
                    .map(|run| run.dev_name())
                    .unwrap_or_else(|| format!(
                        "pithos-{}-{}",
                        ensured.project,
                        std::process::id()
                    ))
            ),
        );
        wrapped = pithos::docker::tmux_wrap(&command);
        &wrapped
    } else {
        &command
    };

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
        },
        command: effective_cmd,
    };
    let result = match target {
        RunTarget::Pi(tail) => pithos::docker::run_pi_request(request, tail),
        RunTarget::Command(_) => pithos::docker::run_request(request),
    };
    match result {
        Ok(status) => ExitCode::from(exit_code_from_status(status)),
        Err(e) => {
            narrate(style, "» ERROR:", &e.to_string());
            ExitCode::from(1)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RebuildStatus {
    NotBuilt,
    Cached,
    RebuildNeeded,
    Unavailable,
}

fn rebuild_status(current_fp: &str, image: Option<&pithos::docker::ImageInfo>) -> RebuildStatus {
    match image {
        None => RebuildStatus::NotBuilt,
        Some(info) => match &info.fingerprint {
            Some(label) if label == current_fp => RebuildStatus::Cached,
            _ => RebuildStatus::RebuildNeeded,
        },
    }
}

fn summarize_config(yaml: &YamlOwned) -> String {
    let toolchains: Vec<String> = pithos::dockerfile::toolchain_names(yaml).collect();
    let apt_count = pithos::dockerfile::apt_package_count(yaml);
    let tc_part = if toolchains.is_empty() {
        "toolchains: none".to_string()
    } else {
        format!("toolchains: {}", toolchains.join(", "))
    };
    let apt_part = match apt_count {
        0 => "extras.apt: none".to_string(),
        1 => "extras.apt: 1 package".to_string(),
        n => format!("extras.apt: {n} packages"),
    };
    format!("{tc_part}; {apt_part}")
}

fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;
    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn render_info(
    project: &str,
    config_summary: &str,
    fingerprint: &str,
    tag: &str,
    image: Option<&pithos::docker::ImageInfo>,
    status: RebuildStatus,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("project:      {project}\n"));
    out.push_str(&format!("config:       {config_summary}\n"));
    out.push_str("scope:        browser-disabled (opt in per run/build with --browser)\n");
    out.push_str(&format!("fingerprint:  {fingerprint}\n"));
    out.push_str(&format!("image:        {tag}\n"));
    if let Some(info) = image {
        out.push_str(&format!("image id:     {}\n", info.id));
        out.push_str(&format!("image size:   {}\n", format_size(info.size_bytes)));
        out.push_str(&format!("created:      {}\n", info.created));
    }
    let status_str = match status {
        RebuildStatus::NotBuilt => "not-built",
        RebuildStatus::Cached => "cached",
        RebuildStatus::RebuildNeeded => "rebuild-needed",
        RebuildStatus::Unavailable => "unavailable",
    };
    out.push_str(&format!("status:       {status_str}\n"));
    out
}

fn run_info(
    cwd: &Path,
    yaml: &YamlOwned,
    pithos_bytes: &[u8],
    dockerfile_content: &str,
    style: Style,
) -> ExitCode {
    let project = match pithos::project::name_from_path(cwd) {
        Some(n) => n,
        None => {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot derive project name from {}", cwd.display()),
            );
            return ExitCode::from(1);
        }
    };
    let tag = format!("pithos:{project}");
    match pithos::config::session_storage(yaml).expect("validated config") {
        pithos::config::SessionStorage::Project => println!(
            "sessions:     project ({})",
            cwd.join(".pi/sessions").display()
        ),
        pithos::config::SessionStorage::Volume => {
            println!("sessions:     volume (pithos-home-{project})")
        }
    }

    let mut installers = BTreeMap::new();
    for name in pithos::dockerfile::toolchain_names(yaml) {
        let Some(bytes) = pithos::embed::installer_bytes(&name) else {
            narrate(
                style,
                "» ERROR:",
                &format!(
                    "no baked installer for toolchain {name:?} \
                     (config validator and embed bundle are out of sync)"
                ),
            );
            return ExitCode::from(1);
        };
        installers.insert(name, bytes.to_vec());
    }
    let base_image_id = match pithos::docker::inspect_local_image_id(pithos::docker::BASE_IMAGE_REF)
    {
        Ok(id) => id,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{e}"));
            return ExitCode::from(1);
        }
    };
    let fingerprint = pithos::fingerprint::compute(
        dockerfile_content,
        pithos_bytes,
        &installers,
        pithos::embed::PI_LAUNCH_SH,
        pithos::embed::ENTRYPOINT_SH,
        &base_image_id,
    );

    let (image, status) = match pithos::docker::inspect_image(&tag) {
        Ok(img_opt) => {
            let status = rebuild_status(&fingerprint, img_opt.as_ref());
            (img_opt, status)
        }
        Err(e) => {
            narrate(
                style,
                "»",
                &format!("docker unreachable; image status unavailable: {e}"),
            );
            (None, RebuildStatus::Unavailable)
        }
    };

    let config_summary = summarize_config(yaml);
    let rendered = render_info(
        &project,
        &config_summary,
        &fingerprint,
        &tag,
        image.as_ref(),
        status,
    );
    print!("{rendered}");
    ExitCode::SUCCESS
}

/// Pure: lowercase, trim, accept `y` or `yes` only. Treats CRLF and trailing
/// whitespace as ignorable. Empty string → false (used by the EOF path in
/// `prompt_confirm`, so piped/CI input without a tty defaults to "no").
fn parse_confirm_answer(line: &str) -> bool {
    let trimmed = line.trim().to_ascii_lowercase();
    trimmed == "y" || trimmed == "yes"
}

/// Narrate the prompt to stderr (newline-terminated, matching house style),
/// read one line from stdin, classify with `parse_confirm_answer`. EOF maps
/// to false — safer default for piped/non-interactive use.
fn prompt_confirm(prompt_msg: &str, style: Style) -> bool {
    narrate(style, "»", prompt_msg);
    let mut buf = String::new();
    match std::io::stdin().read_line(&mut buf) {
        Ok(0) => false,
        Ok(_) => parse_confirm_answer(&buf),
        Err(_) => false,
    }
}

/// Pure: lowercase, trim, accept anything except `n`/`no` as yes.
/// Empty/whitespace-only → yes. Mirrors `parse_confirm_answer` but flips
/// the default for the `.pithos` create-on-missing prompt where Enter
/// should accept the offered minimal stub.
fn parse_confirm_answer_default_yes(line: &str) -> bool {
    let trimmed = line.trim().to_ascii_lowercase();
    !(trimmed == "n" || trimmed == "no")
}

/// Like `prompt_confirm` but yes-default for typed input. EOF still maps
/// to false so non-interactive callers (closed stdin under `assert_cmd`,
/// CI without redirect) don't silently mutate the filesystem.
fn prompt_confirm_default_yes(prompt_msg: &str, style: Style) -> bool {
    narrate(style, "»", prompt_msg);
    let mut buf = String::new();
    match std::io::stdin().read_line(&mut buf) {
        Ok(0) => false,
        Ok(_) => parse_confirm_answer_default_yes(&buf),
        Err(_) => false,
    }
}

/// Pure: render one indented row per image for the candidate list narration.
/// Format: `<tag-or-none>  <id-12>  <created>` — single spaces between fields,
/// the caller adds the `»   ` prefix when narrating each row.
fn render_candidate_lines(images: &[pithos::docker::PithosImage]) -> Vec<String> {
    images
        .iter()
        .map(|img| {
            let tag = img.tag.as_deref().unwrap_or("<none>");
            let id_short: String = img.id.chars().take(12).collect();
            format!("{tag}  {id_short}  {created}", created = img.created)
        })
        .collect()
}

/// Pure: union of dangling and tagged candidate lists, dedupe-by-id.
/// Docker semantics put tagged and dangling-labeled images in disjoint sets,
/// so dedupe is belt-and-suspenders against an upstream bug. Order: dangling
/// first, then tagged (insertion order preserved within each input).
fn merge_candidates(
    dangling: Vec<pithos::docker::PithosImage>,
    tagged: Vec<pithos::docker::PithosImage>,
) -> Vec<pithos::docker::PithosImage> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(dangling.len() + tagged.len());
    for img in dangling.into_iter().chain(tagged) {
        if seen.insert(img.id.clone()) {
            out.push(img);
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum CleanDecision {
    Nothing,
    Prompt(Vec<pithos::docker::PithosImage>),
}

/// Pure: decide what `run_clean` should do given the lists. `all=false`
/// ignores the tagged list entirely (default mode = dangling-only).
fn decide_clean(
    all: bool,
    dangling: Vec<pithos::docker::PithosImage>,
    tagged: Vec<pithos::docker::PithosImage>,
) -> CleanDecision {
    let candidates = if all {
        merge_candidates(dangling, tagged)
    } else {
        dangling
    };
    if candidates.is_empty() {
        CleanDecision::Nothing
    } else {
        CleanDecision::Prompt(candidates)
    }
}

/// Pure: classify per-image removal results into a single (exit_code, lines)
/// pair. Best-effort: every result is rendered. Exit 1 if any `Err` present,
/// 0 if all `Ok`. The trailing `done.` line is emitted only on full success.
fn summarize_removal_outcome(results: &[Result<String, String>]) -> (u8, Vec<String>) {
    let mut lines = Vec::with_capacity(results.len() + 1);
    let mut had_err = false;
    for r in results {
        match r {
            Ok(label) => lines.push(format!("removed {label}")),
            Err(msg) => {
                lines.push(format!("ERROR: {msg}"));
                had_err = true;
            }
        }
    }
    if had_err {
        (1, lines)
    } else {
        lines.push("done.".to_string());
        (0, lines)
    }
}

/// Impure wrapper: list candidates, decide, prompt, remove. Best-effort
/// removal — keeps going past failures, reports each, exits 1 if any failed.
/// Empty list → "No images to clean." exit 0. User says no → "aborted." exit 0.
fn run_clean(all: bool, style: Style) -> ExitCode {
    let dangling = match pithos::docker::list_dangling_pithos_images() {
        Ok(v) => v,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{e}"));
            return ExitCode::from(1);
        }
    };
    let tagged = if all {
        match pithos::docker::list_tagged_pithos_images() {
            Ok(v) => v,
            Err(e) => {
                narrate(style, "» ERROR:", &format!("{e}"));
                return ExitCode::from(1);
            }
        }
    } else {
        Vec::new()
    };

    let decision = decide_clean(all, dangling, tagged);
    let candidates = match decision {
        CleanDecision::Nothing => {
            narrate(style, "»", "No images to clean.");
            return ExitCode::SUCCESS;
        }
        CleanDecision::Prompt(c) => c,
    };

    narrate(style, "»", &format!("Found {} image(s):", candidates.len()));
    for line in render_candidate_lines(&candidates) {
        narrate(style, "»", &format!("  {line}"));
    }

    let prompt = format!("Remove {} image(s)? [y/N]:", candidates.len());
    if !prompt_confirm(&prompt, style) {
        narrate(style, "»", "aborted.");
        return ExitCode::SUCCESS;
    }

    let mut results: Vec<Result<String, String>> = Vec::with_capacity(candidates.len());
    for img in &candidates {
        let label = img
            .tag
            .clone()
            .unwrap_or_else(|| img.id.chars().take(12).collect::<String>());
        match pithos::docker::remove_image(&img.id) {
            Ok(()) => results.push(Ok(label)),
            Err(e) => results.push(Err(format!("cannot remove {label}: {e}"))),
        }
    }

    let (code, lines) = summarize_removal_outcome(&results);
    for line in lines {
        narrate(style, "»", &line);
    }
    ExitCode::from(code)
}

/// Build `Dockerfile.base` in `cwd` into the local `ghcr.io/anton-kochev/pithos:base`
/// tag, for dev-iteration use. `cwd` must be the pithos source tree (the
/// repository checkout where `Dockerfile.base` lives at the root).
///
/// Exit codes:
/// - 2 if `Dockerfile.base` is not found in `cwd` (wrong directory).
/// - 1 if `docker build` fails to spawn or returns non-zero.
/// - 0 on success, after narrating the newly-resolved Image ID.
fn run_rebuild_base(cwd: &Path, style: Style) -> ExitCode {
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

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn creating_a_project_config_preserves_a_file_that_already_exists() {
        let temp = tempfile::tempdir().unwrap();
        let pithos = temp.path().join(".pithos");
        fs::write(&pithos, "# written while the prompt is open\n").unwrap();
        assert_eq!(
            create_minimal_pithos(&pithos).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            fs::read_to_string(&pithos).unwrap(),
            "# written while the prompt is open\n"
        );
    }

    #[test]
    fn browser_cli_respects_opaque_boundaries_defaults_and_broker_restrictions() {
        for prefix in [
            vec!["pithos"],
            vec!["pithos", "run"],
            vec!["pithos", "build"],
        ] {
            match Subcommand::from_args(&args(&prefix)) {
                Subcommand::Run { browser, .. } | Subcommand::Build { browser, .. } => {
                    assert_eq!(browser, BrowserSelection::Disabled)
                }
                other => panic!("{other:?}"),
            }
        }
        for (boundary, target) in [
            ("--pi", RunTarget::Pi(args(&["--browser=headless"]))),
            ("--", RunTarget::Command(args(&["--browser=headless"]))),
            (
                "--session",
                RunTarget::Pi(args(&["--session", "--browser=headless"])),
            ),
            (
                "bash",
                RunTarget::Command(args(&["bash", "--browser=headless"])),
            ),
            (
                "--browserish",
                RunTarget::Pi(args(&["--browserish", "--browser=headless"])),
            ),
            (
                "--no-browser",
                RunTarget::Pi(args(&["--no-browser", "--browser=headless"])),
            ),
        ] {
            assert!(
                matches!(Subcommand::parse_run(&args(&[boundary, "--browser=headless"])), Subcommand::Run { browser: BrowserSelection::Disabled, target: actual, .. } if actual == target)
            );
        }
        assert!(
            matches!(Subcommand::parse_run(&args(&["--browser", "headless"])), Subcommand::Run { browser: BrowserSelection::Enabled(BrowserMode::Headless), target: RunTarget::Command(cmd), .. } if cmd == args(&["headless"]))
        );
        assert!(
            matches!(Subcommand::parse_run(&args(&["--browser", "--pi", "--browser=headless"])), Subcommand::Run { browser: BrowserSelection::Enabled(BrowserMode::Headless), target: RunTarget::Pi(tail), .. } if tail == args(&["--browser=headless"]))
        );
        for grant in ["--broker=status", "--broker=workspace"] {
            for argv in [
                args(&[grant, "--browser=headless"]),
                args(&["--browser=headless", grant]),
            ] {
                assert!(matches!(
                    Subcommand::parse_run(&argv),
                    Subcommand::Run {
                        browser: BrowserSelection::Enabled(BrowserMode::Headless),
                        grant: Some(_),
                        ..
                    }
                ));
                for forbidden in ["--tmux", "--rebuild", "--no-build", "bash", "--session"] {
                    let mut invalid = argv.clone();
                    invalid.push(forbidden.into());
                    assert!(
                        matches!(Subcommand::parse_run(&invalid), Subcommand::Reject { kind: RejectKind::Usage, value } if value == BROKER_ONLY)
                    );
                }
            }
        }
        assert!(matches!(
            Subcommand::from_args(&args(&[
                "pithos",
                "build",
                "--rebuild",
                "--browser",
                "--rebuild"
            ])),
            Subcommand::Build {
                rebuild: true,
                browser: BrowserSelection::Enabled(BrowserMode::Headless)
            }
        ));
        assert!(matches!(
            Subcommand::from_args(&args(&["pithos", "info", "--browser"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                ..
            }
        ));
    }

    #[test]
    fn browser_cli_invalid_equals_modes_are_usage_errors() {
        for flag in [
            "--browser=",
            "--browser=false",
            "--browser=INTERACTIVE",
            "--browser=HOST",
            "--browser=secret-canary",
        ] {
            for prefix in [
                vec!["pithos"],
                vec!["pithos", "run"],
                vec!["pithos", "build"],
            ] {
                let mut argv = args(&prefix);
                argv.push(flag.into());
                let Subcommand::Reject {
                    kind: RejectKind::Usage,
                    value,
                } = Subcommand::from_args(&argv)
                else {
                    panic!("accepted {argv:?}")
                };
                assert!(value.contains("headless") && value.contains("host"));
                assert!(!value.contains("secret-canary"));
            }
        }
    }

    #[test]
    fn browser_cli_rejects_every_second_owned_selection() {
        for first in ["--browser", "--browser=headless", "--browser=host"] {
            for second in ["--browser", "--browser=headless", "--browser=host"] {
                for prefix in [
                    vec!["pithos"],
                    vec!["pithos", "run"],
                    vec!["pithos", "build"],
                ] {
                    let mut argv = args(&prefix);
                    argv.extend(args(&[first, second]));
                    assert!(
                        matches!(
                            Subcommand::from_args(&argv),
                            Subcommand::Reject {
                                kind: RejectKind::Usage,
                                ..
                            }
                        ),
                        "accepted {argv:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn browser_cli_spellings_select_invocation_mode() {
        use pithos::browser::{BrowserMode, BrowserSelection};
        let mut spellings = vec![
            ("--browser", BrowserMode::Headless),
            ("--browser=headless", BrowserMode::Headless),
        ];
        if cfg!(target_os = "macos") {
            spellings.push(("--browser=host", BrowserMode::Host));
        }
        for (flag, mode) in spellings {
            for prefix in [
                vec!["pithos"],
                vec!["pithos", "run"],
                vec!["pithos", "build"],
            ] {
                let mut argv = args(&prefix);
                argv.push(flag.into());
                match Subcommand::from_args(&argv) {
                    Subcommand::Run { browser, .. } | Subcommand::Build { browser, .. } => {
                        assert_eq!(browser, BrowserSelection::Enabled(mode))
                    }
                    other => panic!("browser selection rejected: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn browser_cli_explains_removed_interactive_mode_and_host_platform() {
        for prefix in [
            vec!["pithos"],
            vec!["pithos", "run"],
            vec!["pithos", "build"],
        ] {
            let mut argv = args(&prefix);
            argv.push("--browser=interactive".into());
            let Subcommand::Reject {
                kind: RejectKind::Usage,
                value,
            } = Subcommand::from_args(&argv)
            else {
                panic!("accepted {argv:?}")
            };
            assert!(value.contains("removed") && value.contains("--browser=host"));
            if !cfg!(target_os = "macos") {
                let mut argv = args(&prefix);
                argv.push("--browser=host".into());
                assert!(matches!(
                    Subcommand::from_args(&argv),
                    Subcommand::Reject { kind: RejectKind::Usage, value } if value.contains("macOS")
                ));
            }
        }
    }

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
    fn broker_prefix_rejects_malformed_flags_without_echoing_values() {
        for flag in [
            "--broker",
            "--broker=",
            "--broker=unsupported-secret-canary",
            "--broker=STATUS",
            "--broker=status,exec",
            "--broker=status\nsecret-canary",
            "--broker=WORKSPACE",
            "--broker=workspace,exec",
            "--broker=workspace\nsecret-canary",
        ] {
            assert_eq!(
                Subcommand::from_args(&args(&["pithos", "run", flag])),
                Subcommand::Reject {
                    kind: RejectKind::Usage,
                    value: BROKER_USAGE.into(),
                },
                "malformed flag must not be forwarded"
            );
        }
    }

    #[test]
    fn broker_prefix_rejects_duplicate_flags() {
        for rest in [
            vec!["--broker=status", "--broker=status"],
            vec!["--broker=status", "--tmux", "--broker=status"],
            vec!["--broker=status", "--broker=secret-canary"],
            vec!["--broker=status", "--broker"],
            vec!["--broker=workspace", "--broker=workspace"],
            vec!["--broker=workspace", "--tmux", "--broker=status"],
            vec!["--broker=status", "--broker=workspace"],
            vec!["--broker=workspace", "--broker=secret-canary"],
            vec!["--broker=workspace", "--broker"],
        ] {
            assert_eq!(
                Subcommand::parse_run(&args(&rest)),
                Subcommand::Reject {
                    kind: RejectKind::Usage,
                    value: BROKER_USAGE.into(),
                }
            );
        }
    }

    #[test]
    fn broker_prefix_rejects_options_managed_pi_cannot_honor() {
        for argv in [
            vec!["pithos", "--broker=status", "--tmux"],
            vec!["pithos", "run", "--no-build", "--broker=status"],
            vec!["pithos", "run", "--broker=workspace", "--rebuild"],
            vec!["pithos", "--broker=workspace", "--pi", "--session", "x"],
            vec!["pithos", "--broker=workspace", "--session", "secret-canary"],
            vec!["pithos", "run", "--broker=status", "--", "bash"],
            vec!["pithos", "run", "--broker=workspace", "bash"],
        ] {
            assert_eq!(
                Subcommand::from_args(&args(&argv)),
                Subcommand::Reject {
                    kind: RejectKind::Usage,
                    value: BROKER_ONLY.into(),
                },
                "{argv:?}"
            );
        }
    }

    #[test]
    fn broker_flags_in_opaque_tails_never_grant_or_reject() {
        let tail = args(&[
            "--broker=workspace",
            "--broker=status",
            "--broker=status",
            "--broker=unsupported",
            "--broker",
            "--tmux",
            "space and newline\ncanary",
        ]);
        for (boundary, is_pi, keep_boundary) in [
            ("--pi", true, false),
            ("--", false, false),
            ("--unknown-extension", true, true),
            ("--brokerish=status", true, true),
            ("bash", false, true),
        ] {
            let mut argv = args(&["pithos", "run", boundary]);
            argv.extend(tail.iter().cloned());
            let mut expected = Vec::new();
            if keep_boundary {
                expected.push(boundary.to_string());
            }
            expected.extend(tail.iter().cloned());
            assert_eq!(
                Subcommand::from_args(&argv),
                Subcommand::Run {
                    browser: BrowserSelection::Disabled,
                    mode: RunMode::Default,
                    target: if is_pi {
                        RunTarget::Pi(expected)
                    } else {
                        RunTarget::Command(expected)
                    },
                    tmux: false,
                    grant: None,
                },
                "host parsing crossed {boundary}"
            );
        }
    }

    #[test]
    fn broker_grant_is_absent_by_default() {
        for argv in [
            vec!["pithos"],
            vec!["pithos", "run"],
            vec!["pithos", "--tmux", "--rebuild"],
        ] {
            assert!(matches!(
                Subcommand::from_args(&args(&argv)),
                Subcommand::Run { grant: None, .. }
            ));
        }
    }

    #[test]
    fn broker_flag_remains_rejected_by_other_subcommands() {
        for command in [
            vec!["build"],
            vec!["help"],
            vec!["version"],
            vec!["info"],
            vec!["clean"],
            vec!["rebuild-base"],
            vec!["sessions", "migrate"],
        ] {
            let mut argv = args(&["pithos"]);
            argv.extend(args(&command));
            argv.push("--broker=status".into());
            assert_eq!(
                Subcommand::from_args(&argv),
                Subcommand::Reject {
                    kind: RejectKind::Flag,
                    value: "--broker=status".into(),
                }
            );
        }
    }

    #[test]
    fn broker_prefix_grants_status_with_a_managed_pi_run() {
        // Status alone cannot launch Pi; the flag approves one managed Pi run
        // plus read-only status, and never the workspace app actions.
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "run", "--broker=status"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec![]),
                tmux: false,
                grant: Some(HostGrant::managed_pi_run()),
            }
        );
    }

    #[test]
    fn broker_prefix_grants_workspace_with_implicit_or_explicit_run() {
        for argv in [
            vec!["pithos", "--broker=workspace"],
            vec!["pithos", "run", "--broker=workspace"],
            vec!["pithos", "run", "--broker=workspace", "--pi"],
        ] {
            assert_eq!(
                Subcommand::from_args(&args(&argv)),
                Subcommand::Run {
                    browser: BrowserSelection::Disabled,
                    mode: RunMode::Default,
                    target: RunTarget::Pi(vec![]),
                    tmux: false,
                    grant: Some(HostGrant::workspace()),
                }
            );
        }
    }

    #[test]
    fn from_args_build_without_flag() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "build"])),
            Subcommand::Build {
                rebuild: false,
                browser: BrowserSelection::Disabled
            }
        );
    }

    #[test]
    fn from_args_build_with_rebuild() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "build", "--rebuild"])),
            Subcommand::Build {
                rebuild: true,
                browser: BrowserSelection::Disabled
            }
        );
    }

    #[test]
    fn from_args_build_rejects_unknown_flag() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "build", "--nope"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "--nope".to_string(),
            }
        );
    }

    #[test]
    fn from_args_no_subcommand_defaults_to_pi() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                grant: None,
                target: RunTarget::Pi(vec![]),
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_typo_is_unknown_subcommand() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "buidl"])),
            Subcommand::Reject {
                kind: RejectKind::Subcommand,
                value: "buidl".to_string(),
            }
        );
    }

    #[test]
    fn from_args_run_accepts_pithos_options() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "run", "--tmux", "--rebuild"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Rebuild,
                grant: None,
                target: RunTarget::Pi(vec![]),
                tmux: true,
            }
        );
    }

    #[test]
    fn from_args_run_rejects_conflicting_build_options() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "run", "--rebuild", "--no-build"])),
            Subcommand::Reject {
                kind: RejectKind::Usage,
                value: "--rebuild and --no-build are mutually exclusive".to_string(),
            }
        );
    }

    #[test]
    fn from_args_fork_and_following_arguments_are_forwarded_to_pi() {
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "--fork",
                "01a0335e",
                "Continue from here",
            ])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec![
                    "--fork".to_string(),
                    "01a0335e".to_string(),
                    "Continue from here".to_string(),
                ]),
                grant: None,
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_all_pi_options_are_opaque() {
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "--provider",
                "openai",
                "--model",
                "gpt-4o",
                "--no-session",
                "-p",
                "Review this",
            ])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec![
                    "--provider".to_string(),
                    "openai".to_string(),
                    "--model".to_string(),
                    "gpt-4o".to_string(),
                    "--no-session".to_string(),
                    "-p".to_string(),
                    "Review this".to_string(),
                ]),
                grant: None,
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_pi_extension_flag_is_forwarded_without_registration() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--plan", "carefully"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                grant: None,
                target: RunTarget::Pi(vec!["--plan".to_string(), "carefully".to_string()]),
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_pithos_options_precede_pi_argument_tail() {
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "--tmux",
                "--no-build",
                "--session",
                "01a0335e",
            ])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::NoBuild,
                grant: None,
                target: RunTarget::Pi(vec!["--session".to_string(), "01a0335e".to_string(),]),
                tmux: true,
            }
        );
    }

    #[test]
    fn from_args_does_not_parse_pithos_options_inside_pi_argument_tail() {
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "--fork",
                "01a0335e",
                "--rebuild",
                "--tmux",
            ])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec![
                    "--fork".to_string(),
                    "01a0335e".to_string(),
                    "--rebuild".to_string(),
                    "--tmux".to_string(),
                ]),
                grant: None,
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_pi_marker_forwards_positional_arguments() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "Review this repository"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                grant: None,
                target: RunTarget::Pi(vec!["Review this repository".to_string()]),
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_pi_marker_forwards_double_dash_to_pi() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "--", "- bullet point"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                grant: None,
                target: RunTarget::Pi(vec!["--".to_string(), "- bullet point".to_string()]),
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_pi_marker_forwards_pithos_option_names() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "--tmux", "--rebuild"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                grant: None,
                target: RunTarget::Pi(vec!["--tmux".to_string(), "--rebuild".to_string(),]),
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_run_accepts_bare_container_command() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "run", "bash", "-lc", "echo hi"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Command(vec![
                    "bash".to_string(),
                    "-lc".to_string(),
                    "echo hi".to_string(),
                ]),
                grant: None,
                tmux: false,
            }
        );
    }

    #[test]
    fn from_args_double_dash_starts_container_command() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "run", "--tmux", "--", "bash"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                grant: None,
                target: RunTarget::Command(vec!["bash".to_string()]),
                tmux: true,
            }
        );
    }

    #[test]
    fn from_args_pi_double_dash_after_option_stays_in_pi_tail() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "-p", "--", "- bullet point"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec![
                    "-p".to_string(),
                    "--".to_string(),
                    "- bullet point".to_string(),
                ]),
                grant: None,
                tmux: false,
            }
        );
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
                let command = effective_command(&target, BrowserSelection::Enabled(mode));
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
            effective_command(&target, BrowserSelection::Enabled(BrowserMode::Host)),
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

        let command = effective_command(&target, BrowserSelection::Disabled);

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
            effective_command(&target, BrowserSelection::Disabled),
            vec!["bash".to_string(), "-lc".to_string(), "echo hi".to_string(),]
        );
    }

    #[test]
    fn pi_arguments_survive_tmux_wrapper() {
        let target = RunTarget::Pi(vec!["--fork".to_string(), "01a0335e".to_string()]);
        let command = effective_command(&target, BrowserSelection::Disabled);

        let wrapped = pithos::docker::tmux_wrap(&command);

        assert_eq!(&wrapped[wrapped.len() - 2..], &["--fork", "01a0335e"]);
    }

    #[test]
    fn from_args_help_bare() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "help"])),
            Subcommand::Help
        );
    }

    #[test]
    fn from_args_version_bare() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "version"])),
            Subcommand::Version
        );
    }

    #[test]
    fn from_args_help_rejects_trailing_arg() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "help", "extra"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "extra".to_string(),
            }
        );
    }

    #[test]
    fn from_args_version_rejects_trailing_arg() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "version", "extra"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "extra".to_string(),
            }
        );
    }

    #[test]
    fn worktree_trust_is_a_host_subcommand_not_a_run_flag() {
        for (verb, trust) in [("trust", true), ("untrust", false)] {
            let cmd = Subcommand::from_args(&args(&["pithos", "worktree", verb]));
            assert_eq!(cmd, Subcommand::WorktreeTrust { trust });
            assert!(!cmd.requires_daemon());
            assert!(!cmd.writes_dockerfile());
        }
        for tail in [
            vec!["pithos", "worktree"],
            vec!["pithos", "worktree", "approve"],
            vec!["pithos", "worktree", "trust", "--yes"],
        ] {
            assert!(matches!(
                Subcommand::from_args(&args(&tail)),
                Subcommand::Reject { .. }
            ));
        }
    }

    #[test]
    fn help_text_lists_all_wired_subcommands() {
        let t = help_text();
        for name in [
            "run",
            "build",
            "info",
            "clean",
            "rebuild-base",
            "help",
            "version",
        ] {
            assert!(t.contains(name), "help missing subcommand {name:?}: {t}");
        }
    }

    #[test]
    fn help_text_documents_broker_launches() {
        let text = help_text();
        assert!(
            text.contains("--broker=status     Managed Pi with a read-only broker status endpoint")
        );
        assert!(text.contains(
            "--broker=workspace  Managed Pi that can also build, run and stop project apps"
        ));
        assert!(
            text.contains("Both launch only Pi: no --tmux, --rebuild, --no-build or arguments.")
        );
        assert!(!text.contains("unavailable"));
    }

    #[test]
    fn help_text_documents_pithos_and_pi_arguments() {
        let t = help_text();
        for flag in ["--rebuild", "--no-build", "--tmux", "--pi"] {
            assert!(t.contains(flag), "help missing pithos option {flag}: {t}");
        }
        for flag in ["--session", "--fork", "--provider", "--model"] {
            assert!(t.contains(flag), "help missing Pi example {flag}: {t}");
        }
        assert!(
            t.contains("forwarded") && t.contains("verbatim"),
            "help does not explain Pi argument forwarding: {t}"
        );
    }

    #[test]
    fn help_text_documents_toolchain_flat_form() {
        // Lock the .pithos toolchain-format section so a refactor that drops
        // it from the prose still fails CI.
        let t = help_text();
        assert!(
            t.contains("Config (.pithos):"),
            "help missing config section: {t}"
        );
        assert!(t.contains("flat form"), "help missing flat-form note: {t}");
        assert!(
            t.contains("dotnet: \"10.0.0\"") && t.contains("node: \"22.14.0\""),
            "help missing flat-form examples: {t}"
        );
        assert!(
            t.contains("Node also") && t.contains("N or N.N"),
            "help missing Node partial-version behavior: {t}"
        );
        assert!(
            t.contains("`version:` keys are not supported"),
            "help missing nested-form warning: {t}"
        );
    }

    #[test]
    fn version_text_matches_cargo_pkg_version() {
        assert_eq!(
            version_text(),
            format!("pithos {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn rebuild_status_not_built_when_no_image() {
        assert_eq!(rebuild_status("abc", None), RebuildStatus::NotBuilt);
    }

    #[test]
    fn rebuild_status_cached_when_fingerprint_matches() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:x".into(),
            size_bytes: 1,
            created: "now".into(),
            fingerprint: Some("abc".into()),
        };
        assert_eq!(rebuild_status("abc", Some(&img)), RebuildStatus::Cached);
    }

    #[test]
    fn rebuild_status_rebuild_needed_when_fingerprint_differs() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:x".into(),
            size_bytes: 1,
            created: "now".into(),
            fingerprint: Some("other".into()),
        };
        assert_eq!(
            rebuild_status("abc", Some(&img)),
            RebuildStatus::RebuildNeeded
        );
    }

    #[test]
    fn rebuild_status_rebuild_needed_when_label_absent() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:x".into(),
            size_bytes: 1,
            created: "now".into(),
            fingerprint: None,
        };
        assert_eq!(
            rebuild_status("abc", Some(&img)),
            RebuildStatus::RebuildNeeded
        );
    }

    #[test]
    fn format_size_bytes_below_kb() {
        assert_eq!(format_size(512), "512 B");
    }

    #[test]
    fn format_size_kb() {
        assert_eq!(format_size(2048), "2.0 KB");
    }

    #[test]
    fn format_size_mb() {
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn format_size_gb() {
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn summarize_config_lists_toolchains_and_apt_count() {
        let yaml = saphyr::YamlOwned::load_from_str(
            "toolchains:\n  rust: \"1.85.0\"\n  dotnet: \"10.0.102\"\nextras:\n  apt: [git, libssl3]\n",
        )
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
        let s = summarize_config(&yaml);
        assert!(s.contains("dotnet"), "{s}");
        assert!(s.contains("rust"), "{s}");
        assert!(s.contains("2 packages"), "{s}");
    }

    #[test]
    fn summarize_config_with_no_toolchains_and_no_apt() {
        let yaml = saphyr::YamlOwned::load_from_str("toolchains: {}\n")
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let s = summarize_config(&yaml);
        assert!(s.contains("toolchains: none"), "{s}");
        assert!(s.contains("extras.apt: none"), "{s}");
    }

    #[test]
    fn every_run_freezes_the_immutable_client_image() {
        assert_eq!(run_image_reference("sha256:expected"), "sha256:expected");
    }

    #[test]
    fn summarize_config_has_no_persistent_browser_state() {
        let yaml = pithos::config::load(b"toolchains: {}").unwrap();
        assert_eq!(
            summarize_config(&yaml),
            "toolchains: none; extras.apt: none"
        );
    }

    #[test]
    fn summarize_config_with_single_apt_uses_singular_package() {
        let yaml = saphyr::YamlOwned::load_from_str("toolchains: {}\nextras:\n  apt: [git]\n")
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let s = summarize_config(&yaml);
        assert!(s.contains("1 package"), "{s}");
        assert!(!s.contains("1 packages"), "{s}");
    }

    #[test]
    fn render_info_includes_all_fields_when_image_present() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:abc".into(),
            size_bytes: 1024 * 1024,
            created: "2026-04-24T10:30:00Z".into(),
            fingerprint: Some("ff".into()),
        };
        let out = render_info(
            "widgets",
            "toolchains: rust; extras.apt: none",
            "ff",
            "pithos:widgets",
            Some(&img),
            RebuildStatus::Cached,
        );
        assert!(out.contains("project:      widgets"), "{out}");
        assert!(out.contains("fingerprint:  ff"), "{out}");
        assert!(out.contains("image:        pithos:widgets"), "{out}");
        assert!(out.contains("image id:     sha256:abc"), "{out}");
        assert!(out.contains("image size:   1.0 MB"), "{out}");
        assert!(out.contains("created:      2026-04-24T10:30:00Z"), "{out}");
        assert!(out.contains("status:       cached"), "{out}");
    }

    #[test]
    fn render_info_omits_image_rows_when_not_built() {
        let out = render_info(
            "widgets",
            "toolchains: none; extras.apt: none",
            "ff",
            "pithos:widgets",
            None,
            RebuildStatus::NotBuilt,
        );
        assert!(out.contains("status:       not-built"), "{out}");
        assert!(!out.contains("image id:"), "{out}");
        assert!(!out.contains("image size:"), "{out}");
        assert!(!out.contains("created:"), "{out}");
    }

    #[test]
    fn render_info_shows_unavailable_status_when_daemon_unreachable() {
        let out = render_info(
            "widgets",
            "toolchains: rust; extras.apt: none",
            "ff",
            "pithos:widgets",
            None,
            RebuildStatus::Unavailable,
        );
        assert!(out.contains("status:       unavailable"), "{out}");
        assert!(!out.contains("image id:"), "{out}");
    }

    #[test]
    fn from_args_info_bare() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "info"])),
            Subcommand::Info
        );
    }

    #[test]
    fn from_args_info_rejects_trailing_arg() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "info", "extra"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "extra".to_string(),
            }
        );
    }

    #[test]
    fn from_args_clean_bare() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "clean"])),
            Subcommand::Clean { all: false }
        );
    }

    #[test]
    fn from_args_clean_all() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "clean", "--all"])),
            Subcommand::Clean { all: true }
        );
    }

    #[test]
    fn from_args_clean_double_all_is_idempotent() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "clean", "--all", "--all"])),
            Subcommand::Clean { all: true }
        );
    }

    #[test]
    fn from_args_clean_rejects_unknown_flag() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "clean", "--nope"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "--nope".to_string(),
            }
        );
    }

    #[test]
    fn from_args_clean_rejects_trailing_positional() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "clean", "extra"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "extra".to_string(),
            }
        );
    }

    #[test]
    fn from_args_clean_rejects_all_after_positional() {
        // Locks the no-positional-cmd policy: a positional anywhere in `clean`
        // is a reject, even if `--all` follows.
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "clean", "extra", "--all"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "extra".to_string(),
            }
        );
    }

    #[test]
    fn subcommand_clean_does_not_write_dockerfile() {
        assert!(!Subcommand::Clean { all: false }.writes_dockerfile());
        assert!(!Subcommand::Clean { all: true }.writes_dockerfile());
    }

    #[test]
    fn subcommand_clean_requires_daemon() {
        assert!(Subcommand::Clean { all: false }.requires_daemon());
        assert!(Subcommand::Clean { all: true }.requires_daemon());
    }

    #[test]
    fn from_args_rebuild_base_bare() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "rebuild-base"])),
            Subcommand::RebuildBase
        );
    }

    #[test]
    fn from_args_rebuild_base_rejects_unknown_flag() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "rebuild-base", "--foo"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "--foo".to_string(),
            }
        );
    }

    #[test]
    fn from_args_rebuild_base_rejects_trailing_positional() {
        // Mirrors `help extra` / `version extra` / `info extra` — a positional
        // after a zero-arg subcommand is a Flag-kind reject.
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "rebuild-base", "extra"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "extra".to_string(),
            }
        );
    }

    #[test]
    fn subcommand_rebuild_base_requires_daemon() {
        assert!(Subcommand::RebuildBase.requires_daemon());
    }

    #[test]
    fn subcommand_rebuild_base_does_not_write_dockerfile() {
        // The per-project Dockerfile under .pithos.d/ is never emitted by
        // rebuild-base — locks the short-circuit in main().
        assert!(!Subcommand::RebuildBase.writes_dockerfile());
    }

    #[test]
    fn help_text_lists_rebuild_base() {
        // Lock the rebuild-base entry in `pithos help` so a refactor that
        // drops it from the prose still fails CI.
        let t = help_text();
        assert!(t.contains("rebuild-base"), "help missing rebuild-base: {t}");
    }

    #[test]
    fn parse_confirm_answer_accepts_y_lowercase() {
        assert!(parse_confirm_answer("y"));
        assert!(parse_confirm_answer("y\n"));
    }

    #[test]
    fn parse_confirm_answer_accepts_yes_lowercase() {
        assert!(parse_confirm_answer("yes"));
        assert!(parse_confirm_answer("yes\n"));
    }

    #[test]
    fn parse_confirm_answer_accepts_mixed_case_yes() {
        assert!(parse_confirm_answer("Y"));
        assert!(parse_confirm_answer("YES"));
        assert!(parse_confirm_answer("Yes"));
        assert!(parse_confirm_answer("YeS"));
    }

    #[test]
    fn parse_confirm_answer_treats_crlf_like_lf() {
        assert!(parse_confirm_answer("y\r\n"));
        assert!(parse_confirm_answer("yes\r\n"));
    }

    #[test]
    fn parse_confirm_answer_rejects_n_no_empty_garbage() {
        assert!(!parse_confirm_answer("n"));
        assert!(!parse_confirm_answer("no"));
        assert!(!parse_confirm_answer("garbage"));
    }

    #[test]
    fn parse_confirm_answer_rejects_whitespace_only() {
        assert!(!parse_confirm_answer("   "));
        assert!(!parse_confirm_answer("\t\n"));
    }

    #[test]
    fn parse_confirm_answer_rejects_yep_and_other_near_matches() {
        assert!(!parse_confirm_answer("yep"));
        assert!(!parse_confirm_answer("yeah"));
        assert!(!parse_confirm_answer("ya"));
    }

    #[test]
    fn parse_confirm_answer_rejects_empty_string() {
        // Locks the EOF→false invariant via the pure path. `prompt_confirm`'s
        // Ok(0) branch returns false directly, but if a future refactor pipes
        // the empty string through `parse_confirm_answer`, the answer stays no.
        assert!(!parse_confirm_answer(""));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_empty() {
        // Empty line / Enter without typing → yes (default-accept).
        assert!(parse_confirm_answer_default_yes(""));
        assert!(parse_confirm_answer_default_yes("\n"));
        assert!(parse_confirm_answer_default_yes("\r\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_whitespace_only() {
        assert!(parse_confirm_answer_default_yes("   "));
        assert!(parse_confirm_answer_default_yes("\t\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_y_yes_mixed_case() {
        assert!(parse_confirm_answer_default_yes("y"));
        assert!(parse_confirm_answer_default_yes("Y"));
        assert!(parse_confirm_answer_default_yes("yes"));
        assert!(parse_confirm_answer_default_yes("YES"));
        assert!(parse_confirm_answer_default_yes("Yes\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_rejects_n_and_no() {
        assert!(!parse_confirm_answer_default_yes("n"));
        assert!(!parse_confirm_answer_default_yes("N"));
        assert!(!parse_confirm_answer_default_yes("no"));
        assert!(!parse_confirm_answer_default_yes("NO"));
        assert!(!parse_confirm_answer_default_yes("no\n"));
        assert!(!parse_confirm_answer_default_yes("No\r\n"));
    }

    #[test]
    fn parse_confirm_answer_default_yes_accepts_garbage_as_yes() {
        // Non-`n`/`no` typed input is treated as accept — symmetric with the
        // default-no parser's rule that anything not `y`/`yes` is reject.
        assert!(parse_confirm_answer_default_yes("garbage"));
        assert!(parse_confirm_answer_default_yes("yep"));
        assert!(parse_confirm_answer_default_yes("nope"));
    }

    #[test]
    fn render_candidate_lines_empty_list_returns_empty_vec() {
        assert!(render_candidate_lines(&[]).is_empty());
    }

    #[test]
    fn render_candidate_lines_emits_one_row_per_image() {
        let imgs = vec![
            pithos::docker::PithosImage {
                id: "sha256:abc123def456ghi".into(),
                tag: Some("pithos:widgets".into()),
                created: "2026-04-24".into(),
            },
            pithos::docker::PithosImage {
                id: "sha256:zzz999".into(),
                tag: None,
                created: "2026-04-25".into(),
            },
        ];
        let lines = render_candidate_lines(&imgs);
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn render_candidate_lines_preserves_input_order() {
        let imgs = vec![
            pithos::docker::PithosImage {
                id: "sha256:first".into(),
                tag: Some("pithos:a".into()),
                created: "2026-04-24".into(),
            },
            pithos::docker::PithosImage {
                id: "sha256:second".into(),
                tag: Some("pithos:b".into()),
                created: "2026-04-25".into(),
            },
        ];
        let lines = render_candidate_lines(&imgs);
        assert!(lines[0].contains("pithos:a"));
        assert!(lines[1].contains("pithos:b"));
    }

    #[test]
    fn render_candidate_lines_handles_dangling_tag() {
        let imgs = vec![pithos::docker::PithosImage {
            id: "sha256:abc".into(),
            tag: None,
            created: "2026-04-24".into(),
        }];
        let lines = render_candidate_lines(&imgs);
        assert!(lines[0].contains("<none>"), "{:?}", lines);
    }

    fn img(id: &str, tag: Option<&str>) -> pithos::docker::PithosImage {
        pithos::docker::PithosImage {
            id: id.to_string(),
            tag: tag.map(String::from),
            created: "2026-04-24".into(),
        }
    }

    #[test]
    fn merge_candidates_dedupes_by_id() {
        let dangling = vec![img("sha256:a", None)];
        let tagged = vec![
            img("sha256:a", Some("pithos:x")),
            img("sha256:b", Some("pithos:y")),
        ];
        let merged = merge_candidates(dangling, tagged);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "sha256:a");
        // First wins: dangling entry preserved over the tagged duplicate.
        assert!(merged[0].tag.is_none());
        assert_eq!(merged[1].id, "sha256:b");
    }

    #[test]
    fn merge_candidates_preserves_dangling_first_then_tagged_order() {
        let dangling = vec![img("sha256:d1", None), img("sha256:d2", None)];
        let tagged = vec![img("sha256:t1", Some("pithos:x"))];
        let merged = merge_candidates(dangling, tagged);
        assert_eq!(merged[0].id, "sha256:d1");
        assert_eq!(merged[1].id, "sha256:d2");
        assert_eq!(merged[2].id, "sha256:t1");
    }

    #[test]
    fn merge_candidates_with_empty_inputs_returns_empty() {
        assert!(merge_candidates(Vec::new(), Vec::new()).is_empty());
    }

    #[test]
    fn decide_clean_returns_nothing_for_empty_dangling_when_not_all() {
        assert_eq!(decide_clean(false, vec![], vec![]), CleanDecision::Nothing);
    }

    #[test]
    fn decide_clean_returns_nothing_for_empty_union_when_all() {
        assert_eq!(decide_clean(true, vec![], vec![]), CleanDecision::Nothing);
    }

    #[test]
    fn decide_clean_returns_prompt_for_dangling_only_when_not_all() {
        let d = vec![img("sha256:a", None)];
        match decide_clean(false, d, vec![]) {
            CleanDecision::Prompt(v) => assert_eq!(v.len(), 1),
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    #[test]
    fn decide_clean_returns_prompt_for_union_when_all() {
        let d = vec![img("sha256:a", None)];
        let t = vec![img("sha256:b", Some("pithos:x"))];
        match decide_clean(true, d, t) {
            CleanDecision::Prompt(v) => assert_eq!(v.len(), 2),
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    #[test]
    fn decide_clean_ignores_tagged_when_not_all() {
        // Locks the default-mode contract: tagged images are never considered
        // candidates unless --all is set.
        let t = vec![
            img("sha256:t1", Some("pithos:x")),
            img("sha256:t2", Some("pithos:y")),
        ];
        assert_eq!(decide_clean(false, vec![], t), CleanDecision::Nothing);
    }

    #[test]
    fn summarize_removal_outcome_all_ok_returns_zero() {
        let results: Vec<Result<String, String>> =
            vec![Ok("pithos:a".into()), Ok("pithos:b".into())];
        let (code, lines) = summarize_removal_outcome(&results);
        assert_eq!(code, 0);
        assert!(lines.iter().any(|l| l.contains("removed pithos:a")));
        assert!(lines.iter().any(|l| l.contains("removed pithos:b")));
        assert!(lines.iter().any(|l| l.contains("done")));
    }

    #[test]
    fn summarize_removal_outcome_partial_failure_renders_all_and_returns_one() {
        let results: Vec<Result<String, String>> = vec![
            Ok("pithos:a".into()),
            Err("nope".into()),
            Ok("pithos:c".into()),
        ];
        let (code, lines) = summarize_removal_outcome(&results);
        assert_eq!(code, 1);
        assert!(lines.iter().any(|l| l.contains("removed pithos:a")));
        assert!(lines.iter().any(|l| l.contains("ERROR: nope")));
        assert!(lines.iter().any(|l| l.contains("removed pithos:c")));
        assert!(!lines.iter().any(|l| l.contains("done.")));
    }
}
