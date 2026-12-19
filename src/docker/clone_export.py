"""Export commits and uncommitted changes from a read-only clone volume.

argv:
  1: workspace      Absolute path where the clone volume is mounted read-only.
  2: export_dir     Writable directory where commits.bundle / uncommitted.patch are written.
  3: base_sha       Host-trusted starting commit SHA (40 hex for SHA-1, 64 for SHA-256).
  4: target_branch  Host-derived unique flat branch name (e.g. pithos-clone-<id>).

Security notes:
  - Never reads clone metadata files from `<workspace>/.git/`.
  - Runs every git command with isolated system/global config and explicit
    overrides disabling fsmonitor, hooks, external diff drivers, and custom
    diff prefixes.
  - Residual risk: repo-local `.git/config` + in-tree `.gitattributes`
    `filter.<driver>.clean` can still trigger during `git add -A`; execution is
    confined to this `--network none --cap-drop=ALL --security-opt=no-new-privileges`
    helper container.
"""
import json
import os
import subprocess
import sys
import tempfile

SAFE_GIT_ARGS = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "color.ui=false",
    "-c",
    "color.diff=false",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.external=",
]


def safe_git_env(extra=None):
    env = dict(os.environ)
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = "/dev/null"
    env["GIT_ATTR_NOSYSTEM"] = "1"
    env["GIT_CONFIG_COUNT"] = "1"
    env["GIT_CONFIG_KEY_0"] = "safe.directory"
    env["GIT_CONFIG_VALUE_0"] = "*"
    if extra:
        env.update(extra)
    return env


def run_git(args, cwd, env, text=True):
    result = subprocess.run(
        ["git", *SAFE_GIT_ARGS, *args],
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=text,
    )
    if result.returncode != 0:
        err = result.stderr if text else result.stderr.decode("utf-8", errors="replace")
        out = result.stdout if text else result.stdout.decode("utf-8", errors="replace")
        detail = err.strip() or out.strip()
        raise RuntimeError(f"git {' '.join(args)} failed: {detail}")
    return result.stdout


def main():
    if len(sys.argv) != 5:
        raise RuntimeError(
            "usage: clone_export.py <workspace> <export_dir> <base_sha> <target_branch>"
        )
    workspace, export_dir, base_sha, target_branch = sys.argv[1:5]
    if len(base_sha) not in (40, 64) or any(c not in "0123456789abcdef" for c in base_sha):
        raise RuntimeError(f"invalid base SHA: {base_sha!r}")

    git_dir = os.path.join(workspace, ".git")
    objects_dir = os.path.join(git_dir, "objects")
    env = safe_git_env()

    # Collect commits from HEAD and any other local branches beyond base_sha,
    # mapping them strictly into host-controlled refs inside a temporary bare
    # repo backed by the read-only clone's object store. No untrusted branch
    # name from inside the clone ever enters the bundle or host commands.
    head_sha = run_git(["rev-parse", "--verify", "HEAD"], cwd=workspace, env=env).strip()
    # The temporary bare repo below must use the clone's hash (SHA-1 or SHA-256).
    object_format = run_git(["rev-parse", "--show-object-format"], cwd=workspace, env=env).strip()
    if object_format not in ("sha1", "sha256"):
        raise RuntimeError(f"unsupported object format: {object_format!r}")
    head_count = int(
        run_git(["rev-list", "--count", head_sha, "--not", base_sha], cwd=workspace, env=env).strip()
    )

    branch_lines = run_git(
        ["for-each-ref", "--format=%(objectname)", "refs/heads"],
        cwd=workspace,
        env=env,
    ).splitlines()
    extra_shas = []
    seen_shas = {head_sha}
    for sha in branch_lines:
        sha = sha.strip()
        if not sha or sha in seen_shas:
            continue
        cnt = int(
            run_git(
                ["rev-list", "--count", sha, "--not", base_sha, head_sha],
                cwd=workspace,
                env=env,
            ).strip()
        )
        if cnt > 0:
            seen_shas.add(sha)
            extra_shas.append(sha)

    exported_refs = []
    has_bundle = False
    commit_count = 0

    if head_count > 0 or extra_shas:
        count_args = ["rev-list", "--count"]
        if head_count > 0:
            count_args.append(head_sha)
        count_args.extend(extra_shas)
        count_args.extend(["--not", base_sha])
        commit_count = int(run_git(count_args, cwd=workspace, env=env).strip())

        with tempfile.TemporaryDirectory(prefix="pithos-bundle-") as bundle_tmp:
            bare_dir = os.path.join(bundle_tmp, "bare.git")
            run_git(
                ["init", "--bare", "-q", f"--object-format={object_format}", bare_dir],
                cwd=bundle_tmp,
                env=env,
            )
            alt_file = os.path.join(bare_dir, "objects", "info", "alternates")
            with open(alt_file, "w", encoding="utf-8") as fh:
                fh.write(f"{objects_dir}\n")

            if head_count > 0:
                ref = f"refs/heads/{target_branch}"
                run_git(["update-ref", ref, head_sha], cwd=bare_dir, env=env)
                exported_refs.append(target_branch)
            for idx, sha in enumerate(extra_shas, start=1):
                extra_name = f"{target_branch}-extra-{idx}"
                ref = f"refs/heads/{extra_name}"
                run_git(["update-ref", ref, sha], cwd=bare_dir, env=env)
                exported_refs.append(extra_name)

            bundle_path = os.path.join(export_dir, "commits.bundle")
            run_git(
                ["bundle", "create", bundle_path, "--branches", "--not", base_sha],
                cwd=bare_dir,
                env=env,
            )
            has_bundle = True

    # Stage tracked + untracked changes into a temporary index/object store under
    # /tmp so the clone volume stays strictly read-only during export.
    has_patch = False
    with tempfile.TemporaryDirectory(prefix="pithos-export-") as tmp_dir:
        tmp_objects = os.path.join(tmp_dir, "objects")
        os.makedirs(tmp_objects, exist_ok=True)
        tmp_index = os.path.join(tmp_dir, "index")
        diff_env = safe_git_env(
            {
                "GIT_INDEX_FILE": tmp_index,
                "GIT_OBJECT_DIRECTORY": tmp_objects,
                "GIT_ALTERNATE_OBJECT_DIRECTORIES": objects_dir,
            }
        )

        run_git(["read-tree", "HEAD"], cwd=workspace, env=diff_env)
        run_git(["add", "-A"], cwd=workspace, env=diff_env)
        patch_bytes = run_git(
            [
                "diff",
                "--cached",
                "--binary",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "HEAD",
            ],
            cwd=workspace,
            env=diff_env,
            text=False,
        )
        if patch_bytes:
            patch_path = os.path.join(export_dir, "uncommitted.patch")
            with open(patch_path, "wb") as fh:
                fh.write(patch_bytes)
            has_patch = True

    json.dump(
        {
            "base_sha": base_sha,
            "branch": target_branch,
            "has_head_commits": head_count > 0,
            "exported_refs": exported_refs,
            "commit_count": commit_count,
            "has_bundle": has_bundle,
            "has_patch": has_patch,
        },
        sys.stdout,
    )


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        sys.stderr.write(f"{exc}\n")
        sys.exit(1)
