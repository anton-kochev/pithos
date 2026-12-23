//! Real launcher boundary tests; no Docker daemon is started.
#![cfg(unix)]

use assert_cmd::Command;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::{TempDir, tempdir};

struct Fixture {
    root: TempDir,
    project: PathBuf,
    home: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new(config: Option<&str>) -> Self {
        let root = tempdir().unwrap();
        // The coordinator trusts only canonical paths (macOS TMPDIR is a symlink).
        let base = root.path().canonicalize().unwrap();
        let project = base.join("project");
        let home = base.join("home");
        let bin = base.join("bin");
        for path in [&project, &home, &bin] {
            fs::create_dir(path).unwrap();
        }
        // Use the installed interpreter to avoid overlay-filesystem ETXTBSY.
        std::os::unix::fs::symlink("/bin/sh", bin.join("docker")).unwrap();
        for command in [
            "info",
            "context",
            "version",
            "image",
            "inspect",
            "pull",
            "build",
            "run",
            "network",
            "container",
            "volume",
            "compose",
            "rm",
            "tag",
        ] {
            fs::write(
                project.join(command),
                "printf '%s %s\\n' \"$0\" \"$*\" >> \"$PITHOS_TEST_DOCKER_CALLS\"\nexit 42\n",
            )
            .unwrap();
        }
        if let Some(config) = config {
            fs::write(project.join(".pithos"), config).unwrap();
        }
        Self {
            root,
            project,
            home,
            bin,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("pithos").unwrap();
        command
            .current_dir(&self.project)
            .env_clear()
            .env("PATH", &self.bin)
            .env("HOME", &self.home)
            .env("PITHOS_TEST_DOCKER_CALLS", self.home.join("docker-calls"))
            .env("TMPDIR", self.root.path())
            .env("NO_COLOR", "1")
            .timeout(Duration::from_secs(5));
        command
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn visit(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let kind = entry.file_type().unwrap();
                let content = if kind.is_symlink() {
                    fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec()
                } else if kind.is_file() {
                    fs::read(&path).unwrap()
                } else {
                    Vec::new()
                };
                out.insert(path.strip_prefix(root).unwrap().to_path_buf(), content);
                if kind.is_dir() {
                    visit(root, &path, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(self.root.path(), self.root.path(), &mut out);
        out
    }
}

#[test]
fn fake_docker_records_invocations_even_without_home() {
    let fixture = Fixture::new(None);
    let log = fixture.home.join("docker-calls");
    let output = std::process::Command::new(fixture.bin.join("docker"))
        .current_dir(&fixture.project)
        .env_clear()
        .env("PITHOS_TEST_DOCKER_CALLS", &log)
        .args(["info", "fixture-canary"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(42));
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert_eq!(fs::read_to_string(log).unwrap(), "info fixture-canary\n");
}

const USAGE_LINE: &str = "» usage: pithos [run | build | info | auth | sessions | worktree | clean | rebuild-base | help | version] [options]\n";

/// Any option pithos does not own in the run prefix (including the removed
/// `--broker` and Pi options without `--pi`) is an unknown flag: exit 2
/// before config is read, Docker is called, or host state is touched.
#[test]
fn unknown_run_prefix_flag_exits_two_without_side_effects() {
    for (args, flag) in [
        (vec!["--broker"], "--broker"),
        (vec!["run", "--broker"], "--broker"),
        (vec!["--broker="], "--broker="),
        (vec!["--broker=status"], "--broker=status"),
        (vec!["run", "--broker=workspace"], "--broker=workspace"),
        (
            vec!["--broker=status", "--tmux", "--broker=secret-canary"],
            "--broker=status",
        ),
        (
            vec!["run", "--tmux", "--broker=workspace"],
            "--broker=workspace",
        ),
        (vec!["--unknown", "--broker=status"], "--unknown"),
        (vec!["--continue"], "--continue"),
        (vec!["--rebiuld"], "--rebiuld"),
        (vec!["run", "--tmux", "--model", "x"], "--model"),
    ] {
        let fixture = Fixture::new(Some("malformed: [config-secret-canary\n"));
        let before = fixture.snapshot();
        let result = fixture.command().args(&args).assert().code(2);
        assert!(result.get_output().stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&result.get_output().stderr),
            format!("» ERROR: unknown flag: {flag}\n{USAGE_LINE}"),
            "{args:?}"
        );
        assert!(!fixture.home.join("docker-calls").exists());
        assert_eq!(fixture.snapshot(), before, "{args:?}");
    }
}

#[test]
fn config_cannot_grant_broker_or_docker_authority() {
    for key in ["broker", "docker"] {
        let config =
            format!("toolchains: {{}}\n{key}: {{enabled: true, token: config-secret-canary}}\n");
        assert!(matches!(
            pithos::config::load(config.as_bytes()),
            Err(pithos::config::ConfigError::UnknownTopLevelKey { key: rejected }) if rejected == key
        ));
        let fixture = Fixture::new(Some(&config));
        let before = fixture.snapshot();
        let result = fixture.command().arg("run").assert().code(2);
        assert!(result.get_output().stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&result.get_output().stderr),
            format!(
                "» ERROR: .pithos: unknown top-level key `{key}`; valid keys: `toolchains`, `extras`, `pi`, `sessions`, `postgres`, `env`, `host_access`, `github`, `egress`\n"
            )
        );
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn ungranted_opaque_tails_preserve_the_legacy_config_path() {
    let fixture = Fixture::new(Some("toolchains: {}\nunknown: true\n"));
    let before = fixture.snapshot();
    let baseline = fixture.command().assert().code(2).get_output().clone();
    for argv in [
        vec!["run"],
        vec!["--pi", "--broker=status", "--broker=secret-canary"],
        vec!["run", "--", "--broker=status", "--broker"],
        vec!["run", "bash", "--broker=status"],
        vec!["--pi", "--broker=workspace"],
        vec!["run", "--", "--broker=workspace"],
        vec!["run", "bash", "--broker=workspace"],
    ] {
        let result = fixture
            .command()
            .env("PITHOS_BROKER", "status")
            .args(argv)
            .assert()
            .code(2);
        assert_eq!(result.get_output().stdout, baseline.stdout);
        assert_eq!(result.get_output().stderr, baseline.stderr);
        assert_eq!(fixture.snapshot(), before);
    }
}

/// `postgres:` and `env:` only ever worked in the removed broker mode; a
/// plain run would have to put env values on Docker's command line.
#[test]
fn broker_only_config_blocks_are_refused_on_run() {
    for (key, config) in [
        (
            "postgres",
            "toolchains: {}\npostgres: {version: \"17.10\", database: app}\n",
        ),
        ("env", "toolchains: {}\nenv: {APP_MODE: \"dev\"}\n"),
    ] {
        for args in [vec![], vec!["run"], vec!["run", "--no-build"]] {
            let fixture = Fixture::new(Some(config));
            let before = fixture.snapshot();
            let result = fixture.command().args(&args).assert().code(2);
            assert!(result.get_output().stdout.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&result.get_output().stderr),
                format!("» ERROR: .pithos {key}: was removed with broker mode; delete the block\n"),
                "{key} {args:?}"
            );
            assert!(!fixture.home.join("docker-calls").exists());
            assert_eq!(fixture.snapshot(), before, "{key} {args:?}");
        }
    }
}
