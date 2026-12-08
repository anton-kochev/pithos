#!/usr/bin/env python3
"""Disposable host acceptance fixtures for WT-02H; never target a user's repository."""
import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import platform
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile


MIGRATED_PACKAGES = {"guild": "0.17.0", "atlas": "0.11.2", "plan": "0.7.1", "telos": "0.8.0"}
LEGACY_PACKAGES = {"guild": "0.16.0", "atlas": "0.11.1", "plan": "0.7.0", "telos": "0.7.0"}
STEPS = tuple(f"{mode}-{action}" for mode in ("plain", "managed")
              for action in ("plan", "decline", "approve", "api-a", "api-b"))
SAMPLE = "original first line\n" + "".join(f"unchanged {i}\n" for i in range(16)) + "original last line\n"
# Resolve tools before any container can write into a fixture. Never search relative PATH entries from its cwd.
HOST_PATH = os.pathsep.join(part for part in os.environ.get("PATH", os.defpath).split(os.pathsep)
                           if Path(part).is_absolute())
_git = shutil.which("git", path=HOST_PATH)
GIT_EXECUTABLE = str(Path(_git).resolve(strict=True)) if _git else None


@dataclass(frozen=True)
class Checkout:
    path: Path
    git_dir: Path
    common_dir: Path
    config: bytes
    registration: tuple
    identities: tuple


@dataclass(frozen=True)
class Fixture:
    root: Path
    primary: Checkout
    ordinary: Checkout
    linked: tuple
    legacy: bool


def git_invocation(cwd, *args, repository=None):
    # Host inspection must not pick up the user's Git aliases, filters or signing configuration.
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(PATH=HOST_PATH, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_CEILING_DIRECTORIES=str(cwd), GIT_OPTIONAL_LOCKS="0", GIT_ATTR_NOSYSTEM="1", LC_ALL="C")
    if repository is not None:
        env.update(GIT_DIR=str(repository.git_dir), GIT_COMMON_DIR=str(repository.common_dir),
                   GIT_WORK_TREE=str(repository.path), GIT_INDEX_FILE=str(repository.git_dir / "index"),
                   GIT_OBJECT_DIRECTORY=str(repository.common_dir / "objects"))
    require(GIT_EXECUTABLE, "Git executable unavailable on absolute host PATH")
    # Only host fixture setup/inspection uses these options. Pi runs the acceptance commits with normal hooks.
    argv = [GIT_EXECUTABLE, "--no-pager", "-c", f"core.hooksPath={os.devnull}",
            "-c", "core.fsmonitor=false", "-c", f"core.excludesFile={os.devnull}",
            "-c", f"core.attributesFile={os.devnull}", *args]
    return argv, env


def git(cwd, *args, repository=None, timeout=None):
    argv, env = git_invocation(cwd, *args, repository=repository)
    result = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"Git {args[0]} failed in {cwd}: {result.stderr.decode(errors='replace').strip()}")
    return result.stdout.decode("utf-8", errors="surrogateescape")


def checkout(path):
    dirs = git(path, "rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir").splitlines()
    git_dir, common_dir = (Path(value).resolve(strict=True) for value in dirs)
    registration = () if git_dir == common_dir else tuple(
        (file, file.read_bytes()) for file in (path / ".git", git_dir / "commondir", git_dir / "gitdir"))
    identities = tuple((directory, identity(directory)) for directory in {path, git_dir, common_dir})
    return Checkout(path, git_dir, common_dir, (common_dir / "config").read_bytes(), registration, identities)


def identity(path):
    info = path.stat()
    return info.st_dev, info.st_ino


def present(path):
    return path.exists() or path.is_symlink()


def regular_file(path):
    if path.resolve(strict=True) != path or not path.is_file() or path.stat().st_nlink != 1:
        raise RuntimeError(f"Expected regular unlinked fixture file: {path}")
    return path


def fingerprint(path):
    if not path.exists() and not path.is_symlink():
        return None
    file = regular_file(path)
    return [stat.S_IMODE(file.stat().st_mode), hashlib.sha256(file.read_bytes()).hexdigest()]


def metadata(repo):
    # Called with no fixture container running. Refuse changed registration/config before host Git reads.
    for directory, original_identity in repo.identities:
        if directory.resolve(strict=True) != directory or not directory.is_dir() or identity(directory) != original_identity:
            raise RuntimeError(f"Unexpected fixture directory: {directory}")
    for name in ("commondir", "gitdir"):
        if present(repo.common_dir / name):
            raise RuntimeError("Unexpected fixture common-directory registration")
    for path, original in repo.registration:
        if regular_file(path).read_bytes() != original:
            raise RuntimeError(f"Fixture registration changed: {path}")
    if regular_file(repo.common_dir / "config").read_bytes() != repo.config:
        raise RuntimeError("Fixture Git configuration changed; stop before running Git on the host")
    if present(repo.common_dir / "objects/info/alternates"):
        raise RuntimeError("Unexpected external object store in fixture")
    if any(present(directory / "config.worktree") for directory in {repo.git_dir, repo.common_dir}):
        raise RuntimeError("Unexpected worktree Git configuration")
    files = {}
    for path in sorted(repo.common_dir.rglob("*")):
        if path.is_symlink():
            raise RuntimeError(f"Unexpected symlink in fixture Git metadata: {path}")
        if not path.is_dir():
            files[str(path.relative_to(repo.common_dir))] = fingerprint(path)
    return files


def fixture_git(repo, *args, timeout=None):
    metadata(repo)
    return git(repo.path, *args, repository=repo, timeout=timeout)


def working_files(repo):
    # Compare actual fixture contents, regardless of repository or user ignore rules.
    # Git metadata is captured separately; only the launcher's known runtime outputs are excluded.
    excluded = {Path(".git"), Path(".pi"), Path(".pithos.d/Dockerfile"), Path(".pithos.d/extensions.list")}
    files = {}

    def collect(directory):
        for path in sorted(directory.iterdir()):
            relative = path.relative_to(repo.path)
            if relative in excluded:
                continue
            if path.is_symlink():
                raise RuntimeError(f"Unexpected symlink in fixture working files: {path}")
            if path.is_dir():
                collect(path)
            else:
                files[str(relative)] = fingerprint(path)

    collect(repo.path)
    return files


def snapshot(repo):
    metadata_files = metadata(repo)
    files = working_files(repo)
    return {
        "branch": fixture_git(repo, "symbolic-ref", "HEAD").strip(),
        "head": fixture_git(repo, "rev-parse", "HEAD").strip(),
        "refs": dict(line.split(" ", 1) for line in fixture_git(repo, "for-each-ref", "--format=%(refname) %(objectname)").splitlines()),
        "commit": fixture_git(repo, "cat-file", "commit", "HEAD"),
        "index": regular_file(repo.git_dir / "index").read_bytes().hex(),
        "staged": fixture_git(repo, "ls-files", "--stage", "-z"),
        "index_flags": fixture_git(repo, "ls-files", "-v", "-z"),
        "cached_diff": fixture_git(repo, "diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv"),
        "diff": fixture_git(repo, "diff", "--binary", "--no-ext-diff", "--no-textconv"),
        "status": fixture_git(repo, "status", "--short"),
        "files": files,
        "metadata": metadata_files,
        "hook_log": (repo.git_dir / "wt-baseline-hooks").read_bytes().hex()
                    if (repo.git_dir / "wt-baseline-hooks").exists() else "",
        "hook_message": (repo.git_dir / "wt-baseline-message").read_bytes().hex()
                        if (repo.git_dir / "wt-baseline-message").exists() else "",
    }


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def unchanged(before, after, fields):
    for field in fields:
        require(after[field] == before[field], f"Unexpected change to {field}; inspect the saved snapshots")


def unchanged_hooks(before, after):
    def hooks(state):
        return {name: value for name, value in state["metadata"].items() if name.startswith("hooks/")}
    require(hooks(before) == hooks(after), "Fixture hooks changed")


def verify_decline(before, after):
    unchanged(before, after, ("branch", "head", "refs", "commit", "staged", "index_flags",
                              "cached_diff", "diff", "files", "status", "hook_log", "hook_message"))
    unchanged_hooks(before, after)
    # Docker's stat information can refresh the index without changing staged entries.
    # Retain both raw indexes so this distinction remains visible in the evidence.
    return before["index"] == after["index"]


def verify_linked(before, after):
    unchanged(before, after, before.keys())


def verify_commit(before, after, tree, message):
    unchanged(before, after, ("branch", "staged", "index_flags", "diff", "files"))
    unchanged_hooks(before, after)
    require(after["head"] != before["head"], "No new fixture commit")
    require(after["refs"] == {**before["refs"], before["branch"]: after["head"]},
            "Unexpected ref changes")
    headers, separator, actual_message = after["commit"].partition("\n\n")
    lines = headers.splitlines()
    require(separator and [line[5:] for line in lines if line.startswith("tree ")] == [tree],
            "Commit tree differs from the approved staged tree")
    require([line[7:] for line in lines if line.startswith("parent ")] == [before["head"]],
            "Commit is not exactly one child of the captured parent")
    expected_message = message if message.endswith("\n") else message + "\n"
    require(actual_message == expected_message, "Commit message differs from the approved message")
    require(not after["cached_diff"], "Unexpected staged changes after commit")
    require(bytes.fromhex(after["hook_log"]) == bytes.fromhex(before["hook_log"]) + b"pre-commit\ncommit-msg\n",
            "Expected both fixture hooks to run exactly once")
    require(bytes.fromhex(after["hook_message"]) == expected_message.encode(),
            "Commit-msg hook did not see the approved message")


def verify_result(entries, message, *, approved, commit=None):
    results = [entry for entry in entries if entry["kind"] == "commit-result"]
    require(len(results) == 1, "Expected exactly one create_commit result")
    result = results[0]
    require(result["message"] == message and not result["noVerify"] and not result["isError"],
            "Unexpected tool message, hook bypass or tool error")
    details = result.get("details")
    require(isinstance(details, dict) and details.get("committed") is approved, "Unexpected commit outcome")
    if approved:
        require(details.get("hash") == commit, "Tool did not report the exact observed commit")
    else:
        require(details.get("reason") == "cancelled", "Expected an explicitly declined commit")


def verify_sequence(entries, labels, *, commit_attempt):
    require(entries and entries[0] == {"kind": "session-start", "reason": "startup"},
            "Missing actual fixture session startup")
    # A preparatory reload during login/setup is harmless; the Plan reload must occur in the expected phase.
    start = 1
    while start < len(entries) and entries[start] == {"kind": "session-start", "reason": "reload"}:
        start += 1
    expected = []
    for label in labels:
        if label == "plan-reload":
            expected.append(("session-start", "reload"))
        expected.append(("snapshot", label))
    if commit_attempt:
        expected.append(("commit-result", None))
    actual = [(entry["kind"], entry.get("label") if entry["kind"] == "snapshot" else entry.get("reason"))
              for entry in entries[start:]]
    require(actual == expected, "Missing or unexpected runtime snapshots, reload or controlled commit attempt order")


def verify_snapshots(repo, entries, labels, *, legacy, managed, status):
    reports = [entry for entry in entries if entry["kind"] == "snapshot"]
    require([entry["label"] for entry in reports] == labels, "Missing or unexpected runtime snapshots")
    owner = ("/home/pi/.pi/agent/npm/node_modules/@pithos-kit/guild" if legacy else "/opt/pithos-commit")
    extension = owner + ("/extensions/index.ts" if legacy else "/index.ts")
    skill = owner + "/skills/conventional-commit/SKILL.md"
    for entry in reports:
        require(entry["cwd"] == str(repo.path) and entry["mode"] == "tui" and entry["hasUI"],
                "Expected an actual interactive Pi launch in the fixture")
        require(entry["pi"] == "1.6.0" and entry["packages"] == (LEGACY_PACKAGES if legacy else MIGRATED_PACKAGES),
                "Unexpected Pi or companion versions; do not mix commit workflow owners")
        require(str(repo.path) in entry["mounts"], "Expected the actual workspace mount inside Pi")
        require(sorted(entry["commands"], key=lambda command: command["name"]) == [
            {"name": "commit", "path": extension}, {"name": "skill:conventional-commit", "path": skill}],
            "Expected exactly one command and skill from the selected workflow owner")
        expected_companions = {"guild": "guild", "pithos": "atlas", "plan": "plan", "tasks": "telos"}
        require(sorted(command["name"] for command in entry["companionCommands"]) == sorted(expected_companions),
                "Missing or duplicate selected companion commands")
        for command in entry["companionCommands"]:
            prefix = "/home/pi/.pi/agent/npm/node_modules/@pithos-kit/" + expected_companions[command["name"]] + "/"
            require(command["path"] and command["path"].startswith(prefix), "Unexpected companion command source")
        plan = entry["label"] in ("plan", "plan-reload")
        own_tool = [{"name": "create_commit", "path": extension}]
        require(entry["tools"] == own_tool or (plan and not entry["tools"]), "Unexpected commit tool owner")
        require(entry["planState"] == ("active" if plan else "inactive")
                and ("create_commit" in entry["active"]) != plan
                and ("update_plan_draft" in entry["active"]) == plan,
                "Plan must remove commit access and restore it on exit")
        if not plan:
            require({"guild_handover", "pithos_info", "telos_tasks"}.issubset(entry["active"]),
                    "Missing companion tools outside Plan")
            require(("pithos_app_status" in entry["active"]) == managed, "Unexpected broker tool selection")
        if repo.registration:
            require(entry["pointer"] == repo.registration[0][1].decode() and not entry["pointerVisible"],
                    "Expected the original linked Git pointer with unavailable external metadata")
            require(not any(mount != "/" and repo.git_dir.is_relative_to(Path(mount)) for mount in entry["mounts"]),
                    "Unexpected mount covering external metadata")
            require(entry["status"]["code"] != 0 and "not a git repository" in entry["status"]["stderr"]
                    and entry["metadata"]["code"] != 0, "Missing linked metadata failure was not reproduced")
        else:
            require(entry["status"]["code"] == 0 and entry["status"]["stdout"] == status,
                    "Pi's Git status does not match the ordinary-clone baseline")
            require(entry["metadata"]["code"] == 0 and entry["metadata"]["stdout"].splitlines() ==
                    [str(repo.git_dir), str(repo.common_dir)], "Expected local ordinary Git metadata")


def install_hooks(repo):
    hooks = repo.git_dir / "hooks"
    hooks.mkdir(exist_ok=True)
    for name, body in {
        "pre-commit": "printf 'pre-commit\\n' >> .git/wt-baseline-hooks\n",
        "commit-msg": "printf 'commit-msg\\n' >> .git/wt-baseline-hooks\ncp \"$1\" .git/wt-baseline-message\n",
    }.items():
        path = hooks / name
        path.write_text("#!/bin/sh\nset -eu\n" + body)
        path.chmod(0o755)


def stage_partial(repo, name):
    metadata(repo)
    file = regular_file(repo.path / name)
    if file.read_text() != SAMPLE:
        raise RuntimeError(f"Expected untouched fixture file: {file}")
    staged = SAMPLE.replace("original first line", "approved first line")
    file.write_text(staged)
    fixture_git(repo, "add", "--", name)
    file.write_text(staged.replace("original last line", "unstaged last line"))
    return fixture_git(repo, "write-tree").strip()


def prepare(root, legacy=False):
    root = Path(root).resolve(strict=True)
    if any(root.iterdir()):
        raise RuntimeError("Use a new, empty fixture directory")
    prefix = "pithos-wt-" + secrets.token_hex(6)
    primary, ordinary, first, second = (root / f"{prefix}-{suffix}"
                                         for suffix in ("primary", "ordinary", "api-a", "api-b"))
    primary.mkdir()
    git(primary, "init", "--quiet", "--template=", "--initial-branch=main")
    git(primary, "config", "user.name", "Pithos fixture")
    git(primary, "config", "user.email", "fixture@example.invalid")
    git(primary, "config", "commit.gpgSign", "false")
    packages = LEGACY_PACKAGES if legacy else MIGRATED_PACKAGES
    (primary / ".pithos").write_text('toolchains: {}\npi:\n  version: "1.6.0"\n  extensions:\n' + "".join(
        f'    "@pithos-kit/{name}": "npm:{version}"\n' for name, version in packages.items()))
    (primary / ".gitignore").write_text("/.pi/\n/.pithos.d/Dockerfile\n/.pithos.d/extensions.list\n")
    for name in ("plain.txt", "managed.txt"):
        (primary / name).write_text(SAMPLE)
    (primary / "unrelated.txt").write_text("original unrelated data\n")
    # Seed only synthetic test data. The acceptance commits themselves must use /commit and human approval.
    git(primary, "add", ".pithos", ".gitignore", "plain.txt", "managed.txt", "unrelated.txt")
    git(primary, "commit", "--quiet", "-m", "test: seed disposable fixture")
    git(root, "clone", "--quiet", "--no-local", "--template=", str(primary), str(ordinary))
    git(ordinary, "remote", "remove", "origin")
    git(ordinary, "config", "user.name", "Pithos fixture")
    git(ordinary, "config", "user.email", "fixture@example.invalid")
    git(ordinary, "config", "commit.gpgSign", "false")
    git(primary, "worktree", "add", "--quiet", "-b", "feature-a", str(first))
    git(primary, "worktree", "add", "--quiet", "-b", "feature-b", str(second))
    fixture = Fixture(root, checkout(primary), checkout(ordinary),
                      (checkout(first), checkout(second)), legacy)
    install_hooks(fixture.ordinary)
    for repo in (fixture.ordinary, *fixture.linked):
        stage_partial(repo, "plain.txt")
        (repo.path / "unrelated.txt").write_text("keep this unrelated unstaged edit\n")
        (repo.path / "scratch.txt").write_text("keep this untracked file\n")
        observer = repo.path / ".pi/extensions/wt-baseline.ts"
        observer.parent.mkdir(parents=True)
        observer.write_bytes(Path(__file__).with_name("observer.ts").read_bytes())
    return fixture


def save(fixture, name, data):
    folder = fixture.root / "evidence"
    folder.mkdir(exist_ok=True)
    (folder / f"{name}.json").write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")


def report_entries(repo):
    file = repo.path / ".pi/wt-baseline.jsonl"
    if not file.exists() and not file.is_symlink():
        return []
    return [json.loads(line) for line in regular_file(file).read_text().splitlines()]


def docker_query(executable, environment, *args):
    return subprocess.check_output([str(executable), "--host", environment["DOCKER_HOST"], *args],
                                   env=environment, text=True, timeout=30).strip()


@dataclass(frozen=True)
class DockerConnection:
    executable: Path
    socket: Path
    executable_identity: tuple
    socket_identity: tuple
    daemon: str
    environment: dict

    def query(self, *args):
        return docker_query(self.executable, self.environment, *args)

    def recheck(self):
        selected = shutil.which("docker", path=HOST_PATH)
        require(selected and Path(selected).resolve(strict=True) == self.executable
                and identity(self.executable) == self.executable_identity
                and identity(self.socket) == self.socket_identity,
                "Docker executable or socket changed during qualification")
        require(self.query("info", "--format", "{{.ID}} {{.OSType}} {{.ServerVersion}}") == self.daemon,
                "Docker daemon changed during qualification")


def select_docker(environment):
    require("DOCKER_CONTEXT" not in environment, "Unset DOCKER_CONTEXT; the managed launcher requires an explicit local socket")
    require("DOCKER_CONFIG" not in environment or Path(environment["DOCKER_CONFIG"]).is_absolute(),
            "DOCKER_CONFIG must be an absolute host directory if supplied")
    executable = shutil.which("docker", path=HOST_PATH)
    require(executable, "Docker CLI unavailable; run this on the real host")
    executable = Path(executable).resolve(strict=True)
    host = environment.get("DOCKER_HOST")
    if host is None:
        desktop = Path.home() / ".docker/run/docker.sock"
        socket = desktop if sys.platform == "darwin" and present(desktop) else Path("/var/run/docker.sock")
    else:
        require(host.startswith("unix://") and Path(host[7:]).is_absolute(), "Use a local absolute Unix Docker socket")
        socket = Path(host[7:])
    socket = socket.resolve(strict=True)
    require(stat.S_ISSOCK(socket.stat().st_mode), "Expected a local Docker socket")
    # Pass the same explicit selection to both launchers and all read-only Docker observations.
    env = {**environment, "PATH": HOST_PATH, "DOCKER_HOST": "unix://" + str(socket)}
    daemon = docker_query(executable, env, "info", "--format", "{{.ID}} {{.OSType}} {{.ServerVersion}}")
    require(len(daemon.split()) == 3 and daemon.split()[1] == "linux", "Expected an identifiable Linux-container Docker daemon")
    return DockerConnection(executable, socket, identity(executable), identity(socket), daemon, env)


def ensure_settled(fixture, connection):
    connection.recheck()
    for repo in (fixture.ordinary, *fixture.linked):
        require(not connection.query("ps", "-a", "-q", "--filter", f"volume=pithos-home-{repo.path.name}"),
                f"Fixture {repo.path.name} still has a container consumer; preserve the evidence")
    connection.recheck()


def launch(fixture, executable, repo, mode, label, instructions, connection):
    ensure_settled(fixture, connection)
    previous = report_entries(repo)
    args = [str(executable)] + (["--broker=workspace"] if mode == "managed" else [])
    print(f"\n--- {label}: {repo.path.name} ---\n{instructions}", flush=True)
    input("Press Enter to launch Pithos. Exit Pi when the steps are finished. ")
    ensure_settled(fixture, connection)
    result = subprocess.run(args, cwd=repo.path, env=connection.environment)
    save(fixture, label + "-exit", {"exit": result.returncode})
    ensure_settled(fixture, connection)
    observations = report_entries(repo)
    require(observations[:len(previous)] == previous, "Earlier fixture observations changed")
    entries = observations[len(previous):]
    save(fixture, label + "-runtime", {"exit": result.returncode, "entries": entries})
    return result.returncode, entries


def attest(fixture, label, prompt):
    # A report of an already completed test, not permission to commit.
    observed = input(prompt + " [yes/no] ").strip().lower() == "yes"
    save(fixture, label + "-human", {"observation": prompt, "confirmed": observed})
    require(observed, "Human observation not confirmed; baseline is incomplete")


def run_ordinary(fixture, executable, mode, connection, actions, name):
    if not actions:
        return
    ensure_settled(fixture, connection)
    repo = fixture.ordinary
    tree = stage_partial(repo, name) if name == "managed.txt" else fixture_git(repo, "write-tree").strip()
    message = f"test: qualify {mode} local commit\n\nPreserve the remaining fixture changes."
    command = (f"/commit Use only the already staged hunk of {name}. Do not stage anything else. "
               f"Use subject 'test: qualify {mode} local commit' and body "
               "'Preserve the remaining fixture changes.' separated by a blank line. Keep normal hooks.")
    for action in actions:
        approved = action == "approve"
        plan_only = action == "plan"
        label = f"{mode}-{action}"
        ensure_settled(fixture, connection)
        before = snapshot(repo)
        save(fixture, label + "-before", {"tree": tree, "message": message, "state": before})
        instructions = "/worktree-baseline-snapshot normal\n"
        labels = ["normal"]
        if plan_only:
            instructions += ("/commit --help\n/skill:conventional-commit --help\n"
                             "/plan\n/worktree-baseline-snapshot plan\n/commit\n"
                             "Expect a Plan refusal, then run:\n/reload\n/worktree-baseline-snapshot plan-reload\n"
                             "/commit\nExpect the Plan refusal again.\n"
                             "/plan exit\nChoose 'Exit without publishing' if asked. Wait for Plan to exit.\n"
                             "/worktree-baseline-snapshot restored\n")
            labels += ["plan", "plan-reload", "restored"]
        else:
            instructions += command + ("\nApprove exactly the shown message and staged file." if approved else "\nDecline the commit.")
        code, entries = launch(fixture, executable, repo, mode, label, instructions, connection)
        after = snapshot(repo)
        save(fixture, label + "-after", after)
        require(code == 0, f"Pithos exited with status {code}; inspect the fixture")
        verify_sequence(entries, labels, commit_attempt=not plan_only)
        verify_snapshots(repo, entries, labels, legacy=fixture.legacy,
                         managed=mode == "managed", status=before["status"])
        if not plan_only:
            verify_result(entries, message, approved=approved, commit=after["head"])
        if approved:
            verify_commit(before, after, tree, message)
        else:
            raw_equal = verify_decline(before, after)
            print("Staging preserved. Raw index bytes " + ("unchanged." if raw_equal else "changed; both copies saved."))
        if plan_only:
            attest(fixture, label, "Did both help paths, reload and both Plan refusals work, with no commit confirmation?")
        else:
            attest(fixture, label, "Did exactly one commit confirmation show the full expected message and staged file, "
                   + ("and did you approve it?" if approved else "and did you decline it?"))
        save(fixture, label + "-verified", {"step": label})
        print(f"Verified {label}")


def run_linked(fixture, executable, mode, connection, suffixes):
    repos = (fixture.primary, fixture.ordinary, *fixture.linked)
    for suffix, repo in zip(("api-a", "api-b"), fixture.linked):
        if suffix not in suffixes:
            continue
        label = f"{mode}-{suffix}"
        ensure_settled(fixture, connection)
        before = {item.path.name: snapshot(item) for item in repos}
        save(fixture, label + "-before", before)
        instructions = "/worktree-baseline-snapshot linked"
        if not fixture.legacy:
            instructions += "\n/commit\nExpect refusal before staging or confirmation."
        code, entries = launch(fixture, executable, repo, mode, label, instructions, connection)
        after = {item.path.name: snapshot(item) for item in repos}
        save(fixture, label + "-after", after)
        require(code == 0, f"Pithos exited with status {code}; a launch failure is not missing Git metadata evidence")
        for name in before:
            verify_linked(before[name], after[name])
        verify_sequence(entries, ["linked"], commit_attempt=False)
        verify_snapshots(repo, entries, ["linked"], legacy=fixture.legacy,
                         managed=mode == "managed", status="")
        if not fixture.legacy:
            attest(fixture, label, "Did /commit refuse before staging or opening a commit confirmation?")
        save(fixture, label + "-verified", {"step": label})
        print(f"Verified {label}: actual missing metadata and unchanged host fixture")


def run_selected(fixture, executable, connection, steps):
    for mode in ("plain", "managed"):
        actions = [action for action in ("plan", "decline", "approve") if f"{mode}-{action}" in steps]
        name = "managed.txt" if mode == "managed" and "plain-approve" in steps else "plain.txt"
        run_ordinary(fixture, executable, mode, connection, actions, name)
        run_linked(fixture, executable, mode, connection,
                   [suffix for suffix in ("api-a", "api-b") if f"{mode}-{suffix}" in steps])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pithos", required=True, type=Path, help="Path to the actual host Pithos executable")
    parser.add_argument("--parent", type=Path, default=Path.home(), help="Existing host directory for a new private fixture")
    parser.add_argument("--legacy", action="store_true", help="Historical baseline only: supply the pre-migration Pithos binary")
    parser.add_argument("--step", action="append", choices=STEPS,
                        help="Run only this qualification step; repeat to select more. Default: all steps.")
    args = parser.parse_args()
    steps = [step for step in STEPS if not args.step or step in args.step]
    root = None
    try:
        require(shutil.which("docker", path=HOST_PATH), "Docker CLI unavailable; run this on the real host")
        require(sys.stdin.isatty() and sys.stdout.isatty(), "A human-operated terminal is required")
        require(not os.environ.get("PITHOS_REPO"), "Run without PITHOS_REPO resource overrides for this fixture")
        require((os.geteuid(), os.getegid()) == (501, 20),
                "The ordinary launcher uses 501:20 and the managed launcher uses host IDs; use a matching host account for this fixture")
        executable = args.pithos.resolve(strict=True)
        require(executable.is_file() and os.access(executable, os.X_OK), "Expected an executable Pithos binary")
        connection = select_docker(dict(os.environ))
        root = Path(tempfile.mkdtemp(prefix="pithos-wt-baseline-", dir=args.parent.resolve(strict=True))).resolve()
        print(f"Fixture and evidence retained at {root}", flush=True)
        fixture = prepare(root, legacy=args.legacy)
        repos = (fixture.ordinary, *fixture.linked)
        volumes = {f"pithos-home-{repo.path.name}" for repo in repos}
        connection.recheck()
        require(volumes.isdisjoint(connection.query("volume", "ls", "--format", "{{.Name}}").splitlines()),
                "Fixture home volume unexpectedly exists; refuse to reuse it")
        ensure_settled(fixture, connection)
        save(fixture, "manifest", {
            "platform": platform.platform(), "docker": connection.daemon,
            "docker_executable": str(connection.executable), "docker_socket": str(connection.socket),
            "docker_socket_identity": connection.socket_identity,
            "git": fixture_git(fixture.ordinary, "--version").strip(),
            "pithos": str(executable), "pithos_sha256": hashlib.sha256(executable.read_bytes()).hexdigest(),
            "pithos_version": subprocess.check_output([str(executable), "version"], env=connection.environment, text=True).strip(),
            "legacy": fixture.legacy, "volumes": sorted(volumes), "steps": steps,
            "trees": {str(repo.path): fixture_git(repo, "write-tree").strip() for repo in repos},
        })
        print("Use the fixture's own Pi home. Before ordinary commit steps, use /login and /model if needed.\n"
              "Trust only this synthetic project. No credentials are copied.\n"
              "Enter each command separately and wait for it to finish before the next.")
        run_selected(fixture, executable, connection, steps)
        save(fixture, "completed", {"legacy": fixture.legacy, "steps": steps})
        print(f"Selected host baseline steps completed. Review {root / 'evidence'}. This does not authorize linked host writes.")
        return 0
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError, KeyboardInterrupt, EOFError) as error:
        print(f"Baseline incomplete: {error}", file=sys.stderr)
        if root is not None:
            print(f"Preserved fixture and evidence: {root}. No cleanup or automatic retry.", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
