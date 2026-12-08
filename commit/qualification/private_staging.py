"""WT-03 experiment: private metadata for the synthetic, settled baseline fixture.

This is not a production repository opener or an atomic snapshot mechanism.
The tests own all fixture directories and stop source writers during capture.
"""
import shutil
import tempfile
from pathlib import Path

import host_baseline as baseline


def fixture_source(fixture, slot):
    primary = fixture.primary
    if slot == 'primary':
        baseline.require(primary.path.parent == fixture.root and not primary.registration
                         and primary.git_dir == primary.common_dir == primary.path / '.git',
                         'Unexpected synthetic primary checkout')
        baseline.metadata(primary)
        return primary, 'main'
    baseline.require(slot in (0, 1), "Select the generated primary or one of its two linked worktrees")
    source = fixture.linked[slot]
    expected_branch = ("feature-a", "feature-b")[slot]
    # The approved anchor comes from fixture setup, not from opening a checkout's pointer.
    baseline.require(primary.path.parent == source.path.parent == fixture.root
                     and primary.git_dir == primary.common_dir == primary.path / ".git"
                     and source.common_dir == primary.git_dir
                     and source.git_dir == primary.git_dir / "worktrees" / source.path.name,
                     "Unexpected synthetic fixture registration")
    expected_registration = (
        (source.path / ".git", f"gitdir: {source.git_dir}\n".encode()),
        (source.git_dir / "commondir", b"../..\n"),
        (source.git_dir / "gitdir", f"{source.path / '.git'}\n".encode()),
    )
    baseline.require(source.registration == expected_registration, "Unexpected recorded fixture registration")
    baseline.metadata(primary)
    baseline.metadata(source)
    return source, expected_branch


def capture(fixture, slot):
    baseline.require(slot in (0, 1), 'Whole-object-store control is only for the two linked fixture slots')
    source, expected_branch = fixture_source(fixture, slot)
    before = baseline.snapshot(source)
    baseline.require(before["branch"] == f"refs/heads/{expected_branch}", "Unexpected fixture branch")

    root = Path(tempfile.mkdtemp(prefix="private-stage-", dir=fixture.root)).resolve()
    try:
        baseline.git(root, "init", "--quiet", "--template=", f"--initial-branch={expected_branch}")
        private_dir = root / ".git"
        # Copy only recorded object files and index. Source config, refs, hooks and
        # registration are not copied; the private objects have independent storage.
        for name, expected in before["metadata"].items():
            if not name.startswith("objects/"):
                continue
            target = private_dir / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(baseline.regular_file(source.common_dir / name), target)
            baseline.require(baseline.fingerprint(target) == expected, "Object file changed during fixture capture")
        shutil.copy2(baseline.regular_file(source.git_dir / "index"), private_dir / "index")
        baseline.require((private_dir / "index").read_bytes().hex() == before["index"],
                         "Index changed during fixture capture")
        baseline.git(root, "update-ref", before["branch"], before["head"])
        private = baseline.Checkout(source.path, private_dir, private_dir,
                                    (private_dir / "config").read_bytes(), (),
                                    ((source.path, baseline.identity(source.path)),
                                     (private_dir, baseline.identity(private_dir))))
        baseline.fixture_git(private, "fsck", "--full", "--no-reflogs")
        baseline.unchanged(before, baseline.snapshot(private),
                           ("branch", "head", "staged", "index_flags", "cached_diff", "diff", "status", "files"))
        baseline.verify_linked(before, baseline.snapshot(source))
        baseline.metadata(fixture.primary)
        return private
    except BaseException:
        # Only the newly created synthetic scratch directory is removed; no source repair.
        shutil.rmtree(root)
        raise
