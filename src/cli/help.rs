//! Text for `pithos help` and `pithos version`.

pub(crate) fn version_text() -> String {
    format!("pithos {}", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn help_text() -> String {
    format!(
        "pithos {} — declarative Docker development containers\n\
         \n\
         usage: pithos [run] [PITHOS_OPTIONS] [--pi PI_ARGS...]\n\
                pithos run [PITHOS_OPTIONS] [--] <cmd...>\n\
         \n\
         Commands:\n  \
           run [cmd...]   Build-if-needed, then launch Pi or an explicit command\n  \
           build          Build the image without launching\n  \
           info           Print project config, fingerprint, and image status\n  \
           auth import [path | --from-project] [--provider <name>] [--yes] | status | logout <provider>  Manage host-held LLM provider credentials\n  \
           sessions migrate [--merge]  Copy legacy volume sessions to the project\n  \
           worktree trust | untrust    Allow or revoke shared Git for linked worktrees (run in the primary checkout)\n  \
           clean          Remove dangling pithos images (or all with --all) and leftover clone volumes\n  \
           rebuild-base   Build Dockerfile.base into local :base for dev iteration\n  \
           help           Print this help\n  \
           version        Print the pithos version\n\
         \n\
         Options:\n  \
           run:    --rebuild, --no-build, --tmux, --clone, --browser[=headless|host], --pi <args...>, -- <cmd...>\n  \
           build:  --rebuild, --browser[=headless|host]\n  \
                   Browser is invocation-scoped and default-disabled. --browser selects headless\n  \
                   (sandboxed Chromium); --browser=host drives a dedicated Chrome on this Mac.\n  \
                   Build prepares client/sidecar images only; it starts no browser or services.\n  \
                   info assesses the browser-disabled image; it accepts no browser flags.\n\
         \n\
         Pi arguments:\n  \
           Pi options must come after --pi. Pithos options go first; everything after\n  \
           --pi is forwarded verbatim to Pi, even pithos option names. Any other option\n  \
           before --pi is rejected as an unknown flag. Examples:\n    \
             pithos --pi --continue\n    \
             pithos --pi --session 01a0335e\n    \
             pithos --tmux --pi --fork 01a0335e\n    \
             pithos --pi --provider openai --model gpt-4o -p \"Review this\"\n    \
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn help_text_no_longer_mentions_broker() {
        let text = help_text();
        assert!(!text.contains("--broker"), "{text}");
        assert!(!text.contains("broker"), "{text}");
    }

    #[test]
    fn help_text_documents_pithos_and_pi_arguments() {
        let t = help_text();
        for flag in ["--rebuild", "--no-build", "--tmux", "--clone", "--pi"] {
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
    fn help_text_lists_rebuild_base() {
        // Lock the rebuild-base entry in `pithos help` so a refactor that
        // drops it from the prose still fails CI.
        let t = help_text();
        assert!(t.contains("rebuild-base"), "help missing rebuild-base: {t}");
    }
}
