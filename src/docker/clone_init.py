"""Initialize a per-run clone volume from a read-only local Git mount.

argv:
  1: workspace   Absolute path inside the container where the clone volume is mounted.
  2: branch      Unique flat branch name to check out (e.g. pithos-clone-<id>).
"""
import json
import os
import subprocess
import sys

UID, GID = 501, 20


def safe_git_env():
    # Single-purpose `--network none` helper mounting only the Pithos-validated
    # read-only source and the empty clone volume. Wildcard safe.directory lets
    # cross-UID mounts (e.g. native Linux hosts with UID != 501, including a
    # linked worktree's admin gitdir) clone cleanly without dubious-ownership errors.
    env = dict(os.environ)
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = "/dev/null"
    env["GIT_CONFIG_COUNT"] = "1"
    env["GIT_CONFIG_KEY_0"] = "safe.directory"
    env["GIT_CONFIG_VALUE_0"] = "*"
    return env


def run_git(args, env, cwd=None):
    result = subprocess.run(
        ["git", *args],
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip()
        raise RuntimeError(f"git {' '.join(args)} failed: {detail}")
    return result.stdout


def main():
    if len(sys.argv) < 3:
        raise RuntimeError("usage: clone_init.py <workspace> <branch>")
    workspace = sys.argv[1]
    branch = sys.argv[2]
    source_dir = os.environ.get("PITHOS_CLONE_SOURCE", "/run/pithos-source")

    if os.geteuid() == 0:
        os.makedirs(workspace, exist_ok=True)
        os.chown(workspace, UID, GID)
        os.setgroups([])
        os.setgid(GID)
        os.setuid(UID)

    env = safe_git_env()

    base_sha = run_git(["rev-parse", "--verify", "HEAD"], env=env, cwd=source_dir).strip()
    if len(base_sha) != 40 or any(c not in "0123456789abcdef" for c in base_sha):
        raise RuntimeError(f"unexpected HEAD SHA from source repo: {base_sha!r}")

    # --no-tags avoids copying pre-existing repository tags into the clone.
    run_git(
        ["clone", "--no-hardlinks", "--no-checkout", "--no-tags", source_dir, workspace],
        env=env,
    )
    run_git(["checkout", "-q", "-b", branch, base_sha], env=env, cwd=workspace)

    # Drop any other local branches left behind by `git clone` so only the
    # unique per-run branch exists in the clone for clean bundling.
    branches = run_git(
        ["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        env=env,
        cwd=workspace,
    ).splitlines()
    for existing in branches:
        if existing and existing != branch:
            run_git(["branch", "-D", existing], env=env, cwd=workspace)

    subprocess.run(
        ["git", "remote", "remove", "origin"],
        cwd=workspace,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

    json.dump({"base_sha": base_sha}, sys.stdout)


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        sys.stderr.write(f"{exc}\n")
        sys.exit(1)
