//! Argument parsing: turns argv into a [`Subcommand`].

use pithos::browser::{BrowserMode, BrowserSelection};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RejectKind {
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
pub(crate) enum RunMode {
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
pub(crate) enum RunTarget {
    /// Launch the image's Pi command with these arguments. An empty vector
    /// falls through to the image `CMD`; a non-empty one is materialized from
    /// `PI_LAUNCH_ARGV` before the arguments are appended.
    Pi(Vec<String>),
    /// Replace the image `CMD` with an explicit container command.
    Command(Vec<String>),
}

// Short usage line for fail-fast reject paths. `pithos help` prints the full usage.
pub(crate) const USAGE: &str = "usage: pithos [run | build | info | auth | sessions | worktree | clean | rebuild-base | help | version] [options]";

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) enum AuthAction {
    Import {
        from_project: bool,
        path: Option<String>,
        providers: Vec<String>,
        yes: bool,
    },
    Status,
    Logout {
        provider: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Subcommand {
    Build {
        browser: BrowserSelection,
        rebuild: bool,
    },
    Run {
        browser: BrowserSelection,
        mode: RunMode,
        target: RunTarget,
        tmux: bool,
        clone: bool,
    },
    Info,
    Auth(AuthAction),
    SessionsMigrate {
        merge: bool,
    },
    Clean {
        all: bool,
    },
    RebuildBase,
    WorktreeTrust {
        trust: bool,
    },
    Help,
    Version,
    Reject {
        kind: RejectKind,
        value: String,
    },
}

impl Subcommand {
    pub(crate) fn from_args(args: &[String]) -> Self {
        match args.get(1).map(String::as_str) {
            // Bare `pithos` = `pithos run`: matches common-invocation muscle memory.
            None => Self::parse_run(&[]),
            Some("run") => Self::parse_run(&args[2..]),
            // A leading flag implies `run` too. Pithos consumes its own option
            // prefix; Pi options must come after `--pi`.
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
            Some("auth") => Self::parse_auth(&args[2..]),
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
            Some("worktree") => match &args[2..] {
                [one] if one == "trust" => Self::WorktreeTrust { trust: true },
                [one] if one == "untrust" => Self::WorktreeTrust { trust: false },
                _ => Self::Reject {
                    kind: RejectKind::Usage,
                    value: "usage: pithos worktree trust | untrust".into(),
                },
            },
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
    /// Pithos options form a prefix and only Pithos flags are accepted there;
    /// any other option is rejected as an unknown flag. `--pi` starts an opaque
    /// Pi argument tail that is forwarded verbatim (even Pithos flag names).
    /// A positional or `--` before `--pi` starts an explicit container command.
    fn parse_run(rest: &[String]) -> Self {
        let mut browser = BrowserSelection::Disabled;
        let mut mode = RunMode::Default;
        let mut target = RunTarget::Pi(Vec::new());
        let mut tmux = false;
        let mut clone = false;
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
                "--clone" => clone = true,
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
                // Pi options must follow `--pi`; anything else is a typo or a
                // misplaced Pi option, so refuse it instead of guessing.
                s if s.starts_with('-') => {
                    return Self::Reject {
                        kind: RejectKind::Flag,
                        value: s.to_string(),
                    };
                }
                _ => {
                    target = RunTarget::Command(rest[i..].to_vec());
                    break;
                }
            }
            i += 1;
        }
        Self::Run {
            browser,
            mode,
            target,
            tmux,
            clone,
        }
    }

    fn parse_auth(rest: &[String]) -> Self {
        const AUTH_USAGE: &str = "usage: pithos auth import [path | --from-project] [--provider <name>]... [--yes] | status | logout <provider>";
        const IMPORT_USAGE: &str =
            "usage: pithos auth import [path | --from-project] [--provider <name>]... [--yes]";
        match rest.first().map(String::as_str) {
            Some("import") => {
                let mut from_project = false;
                let mut path: Option<String> = None;
                let mut providers = Vec::new();
                let mut yes = false;
                let mut i = 1;
                while i < rest.len() {
                    if let Some(name) = rest[i].strip_prefix("--provider=") {
                        if name.is_empty() {
                            return Self::Reject {
                                kind: RejectKind::Usage,
                                value: IMPORT_USAGE.into(),
                            };
                        }
                        providers.push(name.to_owned());
                        i += 1;
                        continue;
                    }
                    match rest[i].as_str() {
                        "--from-project" => {
                            if path.is_some() {
                                return Self::Reject {
                                    kind: RejectKind::Usage,
                                    value: IMPORT_USAGE.into(),
                                };
                            }
                            from_project = true;
                        }
                        "--yes" => yes = true,
                        "--provider" => {
                            let Some(name) = rest.get(i + 1).filter(|s| !s.starts_with('-')) else {
                                return Self::Reject {
                                    kind: RejectKind::Usage,
                                    value: IMPORT_USAGE.into(),
                                };
                            };
                            providers.push(name.clone());
                            i += 1;
                        }
                        s if s.starts_with('-') => {
                            return Self::Reject {
                                kind: RejectKind::Flag,
                                value: s.to_owned(),
                            };
                        }
                        positional => {
                            if from_project || path.is_some() {
                                return Self::Reject {
                                    kind: RejectKind::Usage,
                                    value: IMPORT_USAGE.into(),
                                };
                            }
                            path = Some(positional.to_owned());
                        }
                    }
                    i += 1;
                }
                Self::Auth(AuthAction::Import {
                    from_project,
                    path,
                    providers,
                    yes,
                })
            }
            Some("status") => match &rest[1..] {
                [] => Self::Auth(AuthAction::Status),
                [extra, ..] => Self::Reject {
                    kind: RejectKind::Flag,
                    value: extra.clone(),
                },
            },
            Some("logout") => match &rest[1..] {
                [provider] if !provider.starts_with('-') => Self::Auth(AuthAction::Logout {
                    provider: provider.clone(),
                }),
                _ => Self::Reject {
                    kind: RejectKind::Usage,
                    value: "usage: pithos auth logout <provider>".into(),
                },
            },
            _ => Self::Reject {
                kind: RejectKind::Usage,
                value: AUTH_USAGE.into(),
            },
        }
    }

    pub(crate) fn requires_daemon(&self) -> bool {
        matches!(
            self,
            Self::Build { .. }
                | Self::Run { .. }
                | Self::Clean { .. }
                | Self::RebuildBase
                | Self::SessionsMigrate { .. }
                | Self::Auth(AuthAction::Import {
                    from_project: true,
                    ..
                })
        )
    }

    pub(crate) fn writes_dockerfile(&self) -> bool {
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
        _ => {
            return Err("--browser accepts only --browser, --browser=headless or --browser=host");
        }
    };
    Ok(BrowserSelection::Enabled(mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::args;

    #[test]
    fn browser_cli_respects_opaque_boundaries_and_defaults() {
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
                "bash",
                RunTarget::Command(args(&["bash", "--browser=headless"])),
            ),
        ] {
            assert!(
                matches!(Subcommand::parse_run(&args(&[boundary, "--browser=headless"])), Subcommand::Run { browser: BrowserSelection::Disabled, target: actual, .. } if actual == target)
            );
        }
        // Lookalike flags are not browser flags and are not forwarded to Pi.
        for lookalike in ["--session", "--browserish", "--no-browser"] {
            assert_eq!(
                Subcommand::parse_run(&args(&[lookalike, "--browser=headless"])),
                Subcommand::Reject {
                    kind: RejectKind::Flag,
                    value: lookalike.to_string(),
                }
            );
        }
        assert!(
            matches!(Subcommand::parse_run(&args(&["--browser", "headless"])), Subcommand::Run { browser: BrowserSelection::Enabled(BrowserMode::Headless), target: RunTarget::Command(cmd), .. } if cmd == args(&["headless"]))
        );
        assert!(
            matches!(Subcommand::parse_run(&args(&["--browser", "--pi", "--browser=headless"])), Subcommand::Run { browser: BrowserSelection::Enabled(BrowserMode::Headless), target: RunTarget::Pi(tail), .. } if tail == args(&["--browser=headless"]))
        );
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
    fn browser_cli_rejects_unknown_modes_and_host_off_macos() {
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
            assert_eq!(
                value,
                "--browser accepts only --browser, --browser=headless or --browser=host"
            );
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

    #[test]
    fn unknown_flag_in_run_prefix_is_rejected() {
        for (argv, flag) in [
            (vec!["pithos", "--continue"], "--continue"),
            (vec!["pithos", "--rebiuld"], "--rebiuld"),
            (vec!["pithos", "run", "--tmux", "--model", "x"], "--model"),
            (
                vec!["pithos", "--tmux", "--session", "01a0335e"],
                "--session",
            ),
            (vec!["pithos", "-p", "Review this"], "-p"),
            (vec!["pithos", "--broker"], "--broker"),
            (vec!["pithos", "--broker=status"], "--broker=status"),
            (
                vec!["pithos", "run", "--broker=workspace"],
                "--broker=workspace",
            ),
            (
                vec!["pithos", "run", "--tmux", "--brokerish"],
                "--brokerish",
            ),
        ] {
            assert_eq!(
                Subcommand::from_args(&args(&argv)),
                Subcommand::Reject {
                    kind: RejectKind::Flag,
                    value: flag.to_string(),
                },
                "{argv:?}"
            );
        }
    }

    #[test]
    fn unknown_flag_after_valid_flag_still_rejects_before_container_command() {
        // A later `--` or positional does not rescue an earlier unknown flag.
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--nope", "--", "bash"])),
            Subcommand::Reject {
                kind: RejectKind::Flag,
                value: "--nope".to_string(),
            }
        );
    }

    #[test]
    fn broker_flags_in_opaque_tails_are_forwarded() {
        let tail = args(&[
            "--broker=workspace",
            "--broker",
            "--tmux",
            "space and newline\ncanary",
        ]);
        for (boundary, is_pi, keep_boundary) in [
            ("--pi", true, false),
            ("--", false, false),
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
                    clone: false,
                },
                "host parsing crossed {boundary}"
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
                target: RunTarget::Pi(vec![]),
                tmux: false,
                clone: false,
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
                target: RunTarget::Pi(vec![]),
                tmux: true,
                clone: false,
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
                "--pi",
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
                tmux: false,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_all_pi_options_are_opaque() {
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "--pi",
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
                tmux: false,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_pi_extension_flag_is_forwarded_without_registration() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "--plan", "carefully"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec!["--plan".to_string(), "carefully".to_string()]),
                tmux: false,
                clone: false,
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
                "--pi",
                "--session",
                "01a0335e",
            ])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::NoBuild,
                target: RunTarget::Pi(vec!["--session".to_string(), "01a0335e".to_string(),]),
                tmux: true,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_does_not_parse_pithos_options_inside_pi_argument_tail() {
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "--pi",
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
                tmux: false,
                clone: false,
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
                target: RunTarget::Pi(vec!["Review this repository".to_string()]),
                tmux: false,
                clone: false,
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
                target: RunTarget::Pi(vec!["--".to_string(), "- bullet point".to_string()]),
                tmux: false,
                clone: false,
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
                target: RunTarget::Pi(vec!["--tmux".to_string(), "--rebuild".to_string(),]),
                tmux: false,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_pi_marker_forwards_continue() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "--continue"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(args(&["--continue"])),
                tmux: false,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_pithos_flags_then_pi_marker_forward_session() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--tmux", "--pi", "--session", "x"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(args(&["--session", "x"])),
                tmux: true,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_pi_marker_forwards_rebuild_instead_of_consuming_it() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "--rebuild"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(args(&["--rebuild"])),
                tmux: false,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_bare_pi_marker_matches_bare_pithos() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi"])),
            Subcommand::from_args(&args(&["pithos"]))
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
                tmux: false,
                clone: false,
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
                target: RunTarget::Command(vec!["bash".to_string()]),
                tmux: true,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_pi_double_dash_after_option_stays_in_pi_tail() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "-p", "--", "- bullet point"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(vec![
                    "-p".to_string(),
                    "--".to_string(),
                    "- bullet point".to_string(),
                ]),
                tmux: false,
                clone: false,
            }
        );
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
    fn from_args_worktree_trust_and_untrust() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "worktree", "trust"])),
            Subcommand::WorktreeTrust { trust: true }
        );
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "worktree", "untrust"])),
            Subcommand::WorktreeTrust { trust: false }
        );
        let usage = Subcommand::Reject {
            kind: RejectKind::Usage,
            value: "usage: pithos worktree trust | untrust".into(),
        };
        for rejected in [
            &["pithos", "worktree"][..],
            &["pithos", "worktree", "approve"],
            &["pithos", "worktree", "trust", "--yes"],
        ] {
            assert_eq!(Subcommand::from_args(&args(rejected)), usage);
        }
        let worktree = Subcommand::WorktreeTrust { trust: true };
        assert!(!worktree.requires_daemon());
        assert!(!worktree.writes_dockerfile());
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
    fn from_args_clone_flag_applies_to_run_and_stays_opaque_after_pi() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--clone", "--tmux", "--pi", "Review"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(args(&["Review"])),
                tmux: true,
                clone: true,
            }
        );
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "run", "--clone", "--", "bash"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Command(args(&["bash"])),
                tmux: false,
                clone: true,
            }
        );
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "--pi", "--clone"])),
            Subcommand::Run {
                browser: BrowserSelection::Disabled,
                mode: RunMode::Default,
                target: RunTarget::Pi(args(&["--clone"])),
                tmux: false,
                clone: false,
            }
        );
    }

    #[test]
    fn from_args_auth_subcommands() {
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "auth", "import"])),
            Subcommand::Auth(AuthAction::Import {
                from_project: false,
                path: None,
                providers: vec![],
                yes: false,
            })
        );
        assert_eq!(
            Subcommand::from_args(&args(&[
                "pithos",
                "auth",
                "import",
                "--from-project",
                "--provider",
                "google-ai-ultra",
                "--provider=openai",
                "--yes",
            ])),
            Subcommand::Auth(AuthAction::Import {
                from_project: true,
                path: None,
                providers: vec!["google-ai-ultra".into(), "openai".into()],
                yes: true,
            })
        );
        assert!(
            Subcommand::from_args(&args(&["pithos", "auth", "import", "--from-project"]))
                .requires_daemon()
        );
        assert!(!Subcommand::from_args(&args(&["pithos", "auth", "import"])).requires_daemon());
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "auth", "import", "/tmp/auth.json"])),
            Subcommand::Auth(AuthAction::Import {
                from_project: false,
                path: Some("/tmp/auth.json".into()),
                providers: vec![],
                yes: false,
            })
        );
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "auth", "status"])),
            Subcommand::Auth(AuthAction::Status)
        );
        assert_eq!(
            Subcommand::from_args(&args(&["pithos", "auth", "logout", "openai"])),
            Subcommand::Auth(AuthAction::Logout {
                provider: "openai".into(),
            })
        );
        for bad in [
            &["pithos", "auth"][..],
            &["pithos", "auth", "login", "openai"],
            &["pithos", "auth", "import", "--from-project", "/tmp/a"],
            &["pithos", "auth", "import", "--provider"],
            &["pithos", "auth", "import", "--provider="],
            &["pithos", "auth", "logout"],
        ] {
            assert!(
                matches!(
                    Subcommand::from_args(&args(bad)),
                    Subcommand::Reject {
                        kind: RejectKind::Usage,
                        ..
                    }
                ),
                "{bad:?}"
            );
        }
    }
}
