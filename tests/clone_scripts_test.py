"""End-to-end tests for src/docker/clone_init.py and src/docker/clone_export.py.

Runs the real scripts against temporary Git repositories (primary repo with
unrelated tags, detached HEAD, extra branches, malicious branch names,
clone-local diff.noprefix/diff.external config, linked worktree, and a
read-only clone directory) and verifies exported bundles and patches apply
cleanly back into a host checkout.
"""
import json
import os
import pathlib
import stat
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
INIT_SCRIPT = ROOT / "src" / "docker" / "clone_init.py"
EXPORT_SCRIPT = ROOT / "src" / "docker" / "clone_export.py"


def git(cwd, *args):
    res = subprocess.run(
        ["git", *args],
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if res.returncode != 0:
        raise AssertionError(f"git {' '.join(args)} failed: {res.stderr}")
    return res.stdout


def make_repo(path, object_format="sha1"):
    path.mkdir(parents=True, exist_ok=True)
    git(path, "init", "-b", "main", f"--object-format={object_format}")
    git(path, "config", "user.name", "Test User")
    git(path, "config", "user.email", "test@example.com")
    (path / ".gitignore").write_text("ignored.txt\n")
    (path / "tracked.txt").write_text("hello\n")
    git(path, "add", ".gitignore", "tracked.txt")
    git(path, "commit", "-m", "initial")
    base_sha = git(path, "rev-parse", "HEAD").strip()

    # Create a separate branch + tag NOT reachable from `feature` to ensure
    # `--no-tags` prevents unrelated tags from triggering false exports.
    git(path, "checkout", "-q", "-b", "release-line")
    (path / "release.txt").write_text("v1\n")
    git(path, "add", "release.txt")
    git(path, "commit", "-m", "release commit")
    git(path, "tag", "v1.0.0")

    git(path, "checkout", "-q", "main")
    # Uncommitted & ignored files in host repo must NOT end up in the clone.
    (path / "tracked.txt").write_text("dirty host change\n")
    (path / "ignored.txt").write_text("secret\n")
    (path / "untracked.txt").write_text("host untracked\n")
    return base_sha


def chmod_tree_ro(root):
    for dirpath, _dirnames, filenames in os.walk(root, topdown=False):
        for name in filenames:
            p = pathlib.Path(dirpath) / name
            if not p.is_symlink():
                p.chmod(stat.S_IMODE(p.stat().st_mode) & ~0o222)
        p = pathlib.Path(dirpath)
        p.chmod(stat.S_IMODE(p.stat().st_mode) & ~0o222)


def chmod_tree_rw(root):
    for dirpath, _dirnames, filenames in os.walk(root, topdown=True):
        p = pathlib.Path(dirpath)
        p.chmod(stat.S_IMODE(p.stat().st_mode) | 0o700)
        for name in filenames:
            fp = pathlib.Path(dirpath) / name
            if not fp.is_symlink():
                fp.chmod(stat.S_IMODE(fp.stat().st_mode) | 0o600)


class CloneScriptsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.cleanup_temp)
        self.root = pathlib.Path(self.temp.name)
        self.ro_dirs = []

    def cleanup_temp(self):
        for d in self.ro_dirs:
            if d.exists():
                chmod_tree_rw(d)
        self.temp.cleanup()

    def run_init(self, source_dir, workspace, branch):
        cmd = ["python3", str(INIT_SCRIPT), str(workspace), branch]
        env = {**os.environ, "PITHOS_CLONE_SOURCE": str(source_dir)}
        res = subprocess.run(cmd, env=env, capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr)
        return json.loads(res.stdout)

    def run_export(self, workspace, export_dir, base_sha, target_branch):
        export_dir.mkdir(parents=True, exist_ok=True)
        res = subprocess.run(
            [
                "python3",
                str(EXPORT_SCRIPT),
                str(workspace),
                str(export_dir),
                base_sha,
                target_branch,
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        return json.loads(res.stdout)

    def test_init_no_tags_only_clone_branch_and_safe_readonly_export(self):
        host_repo = self.root / "host"
        base_sha = make_repo(host_repo)
        clone_ws = self.root / "clone"
        clone_ws.mkdir()
        target_branch = "pithos-clone-11223344"

        init_reply = self.run_init(host_repo, clone_ws, target_branch)
        self.assertEqual(init_reply["base_sha"], base_sha)
        # Host dirty/ignored/untracked files were NOT copied; no tags; only target branch.
        self.assertEqual((clone_ws / "tracked.txt").read_text(), "hello\n")
        self.assertFalse((clone_ws / "ignored.txt").exists())
        self.assertFalse((clone_ws / "untracked.txt").exists())
        self.assertEqual(git(clone_ws, "tag").strip(), "")
        self.assertEqual(
            git(clone_ws, "for-each-ref", "--format=%(refname:short)", "refs/heads").splitlines(),
            [target_branch],
        )
        # No metadata files stored inside clone .git.
        self.assertFalse((clone_ws / ".git" / "pithos-clone-base").exists())
        self.assertFalse((clone_ws / ".git" / "pithos-clone-branch").exists())

        # Clean clone exports nothing even though host repo had v1.0.0 tag on another branch.
        clean_export = self.run_export(
            clone_ws, self.root / "export-empty", base_sha, target_branch
        )
        self.assertFalse(clean_export["has_bundle"])
        self.assertFalse(clean_export["has_patch"])
        self.assertEqual(clean_export["commit_count"], 0)

        # Configure hostile diff/color settings inside clone .git/config to
        # prove export overrides them (diff.noprefix, diff.external, color.*).
        git(clone_ws, "config", "user.name", "Pi Agent")
        git(clone_ws, "config", "user.email", "pi@example.com")
        git(clone_ws, "config", "diff.noprefix", "true")
        git(clone_ws, "config", "diff.external", "/bin/false")
        git(clone_ws, "config", "color.diff", "always")
        git(clone_ws, "config", "color.ui", "always")

        # Create an extra local branch with its own commit AND a commit on HEAD
        # (even on a weird branch name with shell metacharacters).
        git(clone_ws, "checkout", "-q", "-b", "side-work")
        (clone_ws / "side.txt").write_text("from side branch\n")
        git(clone_ws, "add", "side.txt")
        git(clone_ws, "commit", "-m", "side branch commit")

        git(clone_ws, "checkout", "-q", target_branch)
        git(clone_ws, "checkout", "-q", "-b", "evil;$(id)")
        (clone_ws / "tracked.txt").write_text("committed change\n")
        git(clone_ws, "add", "tracked.txt")
        git(clone_ws, "commit", "-m", "agent commit")
        (clone_ws / "tracked.txt").write_text("uncommitted edit on top\n")
        (clone_ws / "new_file.txt").write_text("brand new untracked\n")
        (clone_ws / "ignored.txt").write_text("must stay ignored\n")

        # Mark the entire clone tree read-only to prove export never writes to it.
        chmod_tree_ro(clone_ws)
        self.ro_dirs.append(clone_ws)

        export_dir = self.root / "export-both"
        reply = self.run_export(clone_ws, export_dir, base_sha, target_branch)
        self.assertEqual(reply["base_sha"], base_sha)
        self.assertEqual(reply["branch"], target_branch)
        self.assertTrue(reply["has_head_commits"])
        self.assertEqual(reply["commit_count"], 2)
        self.assertEqual(
            reply["exported_refs"],
            [target_branch, f"{target_branch}-extra-1"],
        )
        self.assertTrue(reply["has_bundle"])
        self.assertTrue(reply["has_patch"])

        # Bundle heads must never contain the untrusted branch name.
        bundle_heads = git(self.root, "bundle", "list-heads", str(export_dir / "commits.bundle"))
        self.assertNotIn("evil", bundle_heads)
        self.assertIn(f"refs/heads/{target_branch}", bundle_heads)
        self.assertIn(f"refs/heads/{target_branch}-extra-1", bundle_heads)

        # Round-trip into a fresh receiver checkout matching the host base.
        receiver = self.root / "receiver"
        git(self.root, "clone", str(host_repo), str(receiver))
        git(
            receiver,
            "fetch",
            str(export_dir / "commits.bundle"),
            f"{target_branch}:{target_branch}",
        )
        git(receiver, "switch", target_branch)
        self.assertEqual((receiver / "tracked.txt").read_text(), "committed change\n")
        # Patch must contain no ANSI color escapes and apply cleanly despite
        # color.diff=always and diff.noprefix=true in the clone.
        patch_bytes = (export_dir / "uncommitted.patch").read_bytes()
        self.assertNotIn(b"\x1b[", patch_bytes)
        git(receiver, "apply", str(export_dir / "uncommitted.patch"))
        self.assertEqual((receiver / "tracked.txt").read_text(), "uncommitted edit on top\n")
        self.assertEqual((receiver / "new_file.txt").read_text(), "brand new untracked\n")
        self.assertFalse((receiver / "ignored.txt").exists())

    def test_detached_head_commits_export_as_target_clone_branch(self):
        host_repo = self.root / "host-detached"
        base_sha = make_repo(host_repo)
        clone_ws = self.root / "clone-detached"
        clone_ws.mkdir()
        target_branch = "pithos-clone-cafebabe"

        self.run_init(host_repo, clone_ws, target_branch)
        git(clone_ws, "config", "user.name", "Pi Agent")
        git(clone_ws, "config", "user.email", "pi@example.com")
        git(clone_ws, "checkout", "-q", "--detach", "HEAD")
        (clone_ws / "detached.txt").write_text("detached commit\n")
        git(clone_ws, "add", "detached.txt")
        git(clone_ws, "commit", "-m", "commit on detached head")

        export_dir = self.root / "export-detached"
        reply = self.run_export(clone_ws, export_dir, base_sha, target_branch)
        self.assertTrue(reply["has_bundle"])
        self.assertTrue(reply["has_head_commits"])
        self.assertEqual(reply["commit_count"], 1)
        self.assertEqual(reply["exported_refs"], [target_branch])

        receiver = self.root / "receiver-detached"
        git(self.root, "clone", str(host_repo), str(receiver))
        git(
            receiver,
            "fetch",
            str(export_dir / "commits.bundle"),
            f"{target_branch}:{target_branch}",
        )
        git(receiver, "switch", target_branch)
        self.assertEqual((receiver / "detached.txt").read_text(), "detached commit\n")

    def test_sha256_repository_clones_and_exports(self):
        host_repo = self.root / "host-sha256"
        base_sha = make_repo(host_repo, object_format="sha256")
        self.assertEqual(len(base_sha), 64)
        clone_ws = self.root / "clone-sha256"
        clone_ws.mkdir()
        target_branch = "pithos-clone-5ha25600"

        self.assertEqual(self.run_init(host_repo, clone_ws, target_branch)["base_sha"], base_sha)
        git(clone_ws, "config", "user.name", "Pi Agent")
        git(clone_ws, "config", "user.email", "pi@example.com")
        (clone_ws / "sha256.txt").write_text("sha256 commit\n")
        git(clone_ws, "add", "sha256.txt")
        git(clone_ws, "commit", "-m", "commit in a sha256 repo")
        (clone_ws / "sha256.txt").write_text("uncommitted on top\n")

        export_dir = self.root / "export-sha256"
        reply = self.run_export(clone_ws, export_dir, base_sha, target_branch)
        self.assertTrue(reply["has_bundle"])
        self.assertTrue(reply["has_patch"])
        self.assertEqual(reply["commit_count"], 1)

        receiver = self.root / "receiver-sha256"
        git(self.root, "clone", str(host_repo), str(receiver))
        self.assertEqual(git(receiver, "rev-parse", "--show-object-format").strip(), "sha256")
        git(
            receiver,
            "fetch",
            str(export_dir / "commits.bundle"),
            f"{target_branch}:{target_branch}",
        )
        git(receiver, "switch", target_branch)
        self.assertEqual((receiver / "sha256.txt").read_text(), "sha256 commit\n")
        git(receiver, "apply", str(export_dir / "uncommitted.patch"))
        self.assertEqual((receiver / "sha256.txt").read_text(), "uncommitted on top\n")

    def test_init_clones_linked_worktree_from_readonly_source_and_shared_git(self):
        primary = self.root / "primary"
        make_repo(primary)
        worktree = self.root / "wt-feature"
        git(primary, "worktree", "add", "-b", "feat/wt", str(worktree))
        (worktree / "wt.txt").write_text("from worktree\n")
        git(worktree, "add", "wt.txt")
        git(worktree, "commit", "-m", "worktree commit")
        wt_sha = git(worktree, "rev-parse", "HEAD").strip()

        # Make both worktree and primary/.git read-only to mirror :ro mounts.
        chmod_tree_ro(worktree)
        chmod_tree_ro(primary / ".git")
        self.ro_dirs.extend([worktree, primary / ".git"])

        clone_ws = self.root / "clone-wt"
        clone_ws.mkdir()
        init_reply = self.run_init(worktree, clone_ws, "pithos-clone-deadbeef")
        self.assertEqual(init_reply["base_sha"], wt_sha)
        self.assertEqual((clone_ws / "wt.txt").read_text(), "from worktree\n")
        self.assertTrue((clone_ws / ".git").is_dir())

    def test_init_handles_host_branch_literally_named_pithos(self):
        host_repo = self.root / "host-pithos-branch"
        make_repo(host_repo)
        git(host_repo, "checkout", "-q", "-b", "pithos")
        (host_repo / "pithos.txt").write_text("from pithos branch\n")
        git(host_repo, "add", "pithos.txt")
        git(host_repo, "commit", "-m", "commit on branch named pithos")
        pithos_sha = git(host_repo, "rev-parse", "HEAD").strip()

        clone_ws = self.root / "clone-from-pithos-branch"
        clone_ws.mkdir()
        target_branch = "pithos-clone-feedface"
        init_reply = self.run_init(host_repo, clone_ws, target_branch)
        self.assertEqual(init_reply["base_sha"], pithos_sha)
        self.assertEqual(
            git(clone_ws, "for-each-ref", "--format=%(refname:short)", "refs/heads").splitlines(),
            [target_branch],
        )
        self.assertEqual((clone_ws / "pithos.txt").read_text(), "from pithos branch\n")

        # Also prove a commit exported from this clone fetches cleanly back into
        # the host repo that still has the branch literally named `pithos`.
        git(clone_ws, "config", "user.name", "Pi Agent")
        git(clone_ws, "config", "user.email", "pi@example.com")
        (clone_ws / "pithos.txt").write_text("updated in clone\n")
        git(clone_ws, "add", "pithos.txt")
        git(clone_ws, "commit", "-m", "clone edit")
        export_dir = self.root / "export-pithos-branch"
        reply = self.run_export(clone_ws, export_dir, pithos_sha, target_branch)
        self.assertTrue(reply["has_bundle"])
        git(
            host_repo,
            "fetch",
            str(export_dir / "commits.bundle"),
            f"{target_branch}:{target_branch}",
        )
        self.assertIn(
            target_branch,
            git(host_repo, "for-each-ref", "--format=%(refname:short)", "refs/heads").splitlines(),
        )

    def test_init_points_origin_at_the_sources_github_remote_over_https(self):
        cases = [
            ("git@github.com:octo/repo.git", "https://github.com/octo/repo.git"),
            ("ssh://git@github.com/octo/re.po", "https://github.com/octo/re.po.git"),
            ("https://github.com/octo/repo", "https://github.com/octo/repo.git"),
            ("https://gitlab.com/octo/repo.git", None),
            ("https://github.com/octo/repo/extra", None),
            ("https://user:pw@github.com/octo/repo.git", None),
            (None, None),
        ]
        for index, (source_url, expected) in enumerate(cases):
            with self.subTest(source_url=source_url):
                host_repo = self.root / f"host-origin-{index}"
                make_repo(host_repo)
                if source_url:
                    git(host_repo, "remote", "add", "origin", source_url)
                clone_ws = self.root / f"clone-origin-{index}"
                clone_ws.mkdir()
                self.run_init(host_repo, clone_ws, "pithos-clone-0000000" + str(index))
                remotes = git(clone_ws, "remote").split()
                if expected:
                    self.assertEqual(remotes, ["origin"])
                    self.assertEqual(git(clone_ws, "remote", "get-url", "origin").strip(), expected)
                else:
                    self.assertEqual(remotes, [])


if __name__ == "__main__":
    unittest.main()
