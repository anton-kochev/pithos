"""Initialize a per-run clone volume from a read-only local Git mount.

argv:
  1: workspace   Absolute path inside the container where the clone volume is mounted.
  2: branch      Unique flat branch name to check out (e.g. pithos-clone-<id>).
"""
import json
import os
import re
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


# A GitHub remote in any of git's usual spellings. Only these become the
# clone's `origin`, always as plain HTTPS so the host GitHub broker can serve it.
GITHUB_REMOTE = re.compile(
    r"(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)"
    r"([A-Za-z0-9](?:[A-Za-z0-9-]{0,38}))/([A-Za-z0-9._-]{1,100}?)(?:\.git)?/?"
)


def github_origin(url):
    match = GITHUB_REMOTE.fullmatch(url.strip())
    if not match or match.group(2) in (".", ".."):
        return None
    return f"https://github.com/{match.group(1)}/{match.group(2)}.git"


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
    if len(base_sha) not in (40, 64) or any(c not in "0123456789abcdef" for c in base_sha):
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

    # `git clone` pointed origin at the read-only mount. Point it at the
    # source's own GitHub origin instead, so Pi can push its clone branch;
    # drop it when the source has none.
    source_origin = subprocess.run(
        ["git", "remote", "get-url", "origin"],
        cwd=source_dir,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    origin = github_origin(source_origin.stdout) if source_origin.returncode == 0 else None
    if origin:
        run_git(["remote", "set-url", "origin", origin], env=env, cwd=workspace)
    else:
        run_git(["remote", "remove", "origin"], env=env, cwd=workspace)

    json.dump({"base_sha": base_sha}, sys.stdout)


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        sys.stderr.write(f"{exc}\n")
        sys.exit(1)
