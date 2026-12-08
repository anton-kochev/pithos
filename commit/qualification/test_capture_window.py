"""WT-03: native Git locks in newly generated POSIX linked worktrees only."""
import multiprocessing
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import host_baseline as baseline
import capture_window as probe


def hold_until_stopped(fixture, pipe):
    with pipe, probe.observe(fixture, 0):
        pipe.send("ready")
        pipe.recv()


class CaptureWindowTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="pithos-capture-window-")
        self.addCleanup(temp.cleanup)
        self.fixture = baseline.prepare(Path(temp.name))
        self.target, self.other = self.fixture.linked
        self.branch = "refs/heads/feature-a"
        self.parent = baseline.fixture_git(self.target, "rev-parse", "HEAD").strip()
        self.branch_lock = self.target.common_dir / (self.branch + ".lock")
        self.head_lock = self.target.git_dir / "HEAD.lock"

    def assert_only_metadata_changes(self, before, after, permitted):
        baseline.unchanged(before, after, (k for k in before if k != "metadata"))
        old, new = before["metadata"], after["metadata"]
        self.assertLessEqual({k for k in old.keys() | new.keys() if old.get(k) != new.get(k)}, permitted)

    def managed_child(self, process):
        def stop():
            if process.poll() is None:
                process.kill()
            process.communicate(timeout=probe.WAIT)
        self.addCleanup(stop)
        return process

    def prepare_bytes(self):
        return f"start\nverify HEAD {self.parent}\nprepare\n".encode("ascii")

    def test_sole_command_writer_dies_but_git_can_abort_at_eof(self):
        before = baseline.snapshot(self.target)
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "wb") as writer:
            git = self.managed_child(probe.start_verifier(self.target, stdin=reader))
            # This inert peer is the only writer after the parent closes its descriptor.
            owner = self.managed_child(subprocess.Popen(
                [sys.executable, "-I", "-c", "import sys; sys.stdout.buffer.write(sys.argv[1].encode()); "
                 "sys.stdout.flush(); sys.stdin.buffer.read()", self.prepare_bytes().decode("ascii")],
                stdin=subprocess.PIPE, stdout=writer))
        probe.wait_prepared(git)
        self.assertTrue(self.branch_lock.is_file())
        self.assertTrue(self.head_lock.is_file())
        owner.kill()
        owner.wait(timeout=probe.WAIT)
        self.assertEqual(git.wait(timeout=probe.WAIT), 0)
        baseline.verify_linked(before, baseline.snapshot(self.target))

    def test_lost_fixture_owner_leaves_only_its_index_marker_and_retry_refuses(self):
        before = baseline.snapshot(self.target)
        context = multiprocessing.get_context("spawn")
        peer, child = context.Pipe()
        holder = context.Process(target=hold_until_stopped, args=(self.fixture, child))
        with peer, child:
            holder.start()
            try:
                self.assertTrue(peer.poll(probe.WAIT))
                self.assertEqual(peer.recv(), "ready")
                self.assertTrue(self.branch_lock.is_file() and self.head_lock.is_file())
            finally:
                holder.kill()
                holder.join(probe.WAIT)
                self.assertIsNotNone(holder.exitcode)
                holder.close()
        deadline = time.monotonic() + probe.WAIT
        while time.monotonic() < deadline and (self.branch_lock.exists() or self.head_lock.exists()):
            time.sleep(0.01)
        after = baseline.snapshot(self.target)
        lock = self.target.git_dir / "index.lock"
        self.assertTrue(lock.is_file())
        baseline.unchanged(before, after, (k for k in before if k != "metadata"))
        remaining = after["metadata"].copy()
        remaining.pop(str(lock.relative_to(self.target.common_dir)))
        self.assertEqual(remaining, before["metadata"])
        with self.assertRaisesRegex(RuntimeError, r"Busy fixture index: .*index\.lock"):
            with probe.observe(self.fixture, 0):
                self.fail("offered a capture after an interrupted acquisition")
        baseline.verify_linked(after, baseline.snapshot(self.target))

    def test_changed_index_lock_is_reported_and_left_untouched(self):
        lock = self.target.git_dir / "index.lock"
        replacement = self.target.git_dir / "fixture-other-marker"
        replacement.write_bytes(b"not the lock this observation acquired")
        with self.assertRaisesRegex(RuntimeError, "lock changed; left untouched"):
            with probe.observe(self.fixture, 0):
                replacement.replace(lock)
        self.assertEqual(lock.read_bytes(), b"not the lock this observation acquired")
        self.assertFalse(self.branch_lock.exists())
        self.assertFalse(self.head_lock.exists())

    def test_killing_git_leaves_locks_retry_refuses_without_deleting_them(self):
        before = baseline.snapshot(self.target)
        git = self.managed_child(probe.start_verifier(self.target))
        git.stdin.write(self.prepare_bytes())
        git.stdin.flush()
        probe.wait_prepared(git)
        git.kill()
        self.assertNotEqual(git.wait(timeout=probe.WAIT), 0)
        self.assertTrue(self.branch_lock.is_file())
        left_behind = baseline.snapshot(self.target)
        baseline.unchanged(before, left_behind, (k for k in before if k != "metadata"))
        with self.assertRaisesRegex(RuntimeError, r"refused prepare:.*lock"):
            with probe.observe(self.fixture, 0):
                self.fail("offered a capture with a stale transaction")
        baseline.verify_linked(left_behind, baseline.snapshot(self.target))

    def test_busy_head_refuses_without_extra_locks_or_changes(self):
        self.head_lock.write_bytes(b"competing fixture writer")
        before = baseline.snapshot(self.target)
        with self.assertRaisesRegex(RuntimeError, r"HEAD\.lock"):
            with probe.observe(self.fixture, 0):
                self.fail("offered a capture without owning the reference transaction")
        baseline.verify_linked(before, baseline.snapshot(self.target))

    def test_cancelled_observation_discards_transaction_and_keeps_staging(self):
        before = baseline.snapshot(self.target)
        with self.assertRaises(KeyboardInterrupt):
            with probe.observe(self.fixture, 0):
                self.assertTrue(self.branch_lock.is_file())
                raise KeyboardInterrupt()
        baseline.verify_linked(before, baseline.snapshot(self.target))

    def test_same_tip_different_branch_refuses_and_releases_locks(self):
        baseline.fixture_git(self.target, "branch", "same-tip", self.parent)
        baseline.fixture_git(self.target, "symbolic-ref", "HEAD", "refs/heads/same-tip")
        before = baseline.snapshot(self.target)
        self.assertEqual(before["head"], self.parent)
        with self.assertRaisesRegex(RuntimeError, "expected branch"):
            with probe.observe(self.fixture, 0):
                self.fail("offered the wrong branch at the expected parent")
        baseline.verify_linked(before, baseline.snapshot(self.target))

    def test_observed_busy_index_refuses_without_touching_that_lock(self):
        lock = self.target.git_dir / "index.lock"
        with lock.open("xb") as other_writer:
            other_writer.write(b"another operation owns this fixture lock\n")
        before = baseline.snapshot(self.target)
        with self.assertRaisesRegex(RuntimeError, r"index\.lock"):
            with probe.observe(self.fixture, 0):
                self.fail("offered a capture with a busy index")
        baseline.verify_linked(before, baseline.snapshot(self.target))

    def test_index_lock_before_ref_locks_blocks_switch_before_files_change(self):
        primary = self.fixture.primary
        baseline.fixture_git(primary, "switch", "-c", "fixture-alternate")
        (primary.path / "branch-only.txt").write_text("Only on the alternate fixture tip.\n")
        baseline.fixture_git(primary, "add", "--", "branch-only.txt")
        baseline.fixture_git(primary, "commit", "-qm", "test: seed alternate fixture tip")
        baseline.fixture_git(primary, "switch", "main")
        before = baseline.snapshot(self.target)
        with probe.observe(self.fixture, 0) as (_, _, index):
            with self.assertRaisesRegex(RuntimeError, r"index\.lock"):
                baseline.fixture_git(self.target, "switch", "fixture-alternate", timeout=probe.WAIT)
            self.assertEqual(index.read().hex(), before["index"])
        baseline.verify_linked(before, baseline.snapshot(self.target))

    def test_native_move_during_observation_invalidates_result_not_the_move(self):
        destination = self.fixture.root / "moved-feature-a"
        before = baseline.snapshot(self.target)
        with self.assertRaisesRegex(RuntimeError, "registration changed"):
            with probe.observe(self.fixture, 0) as (_, _, index):
                baseline.fixture_git(self.fixture.primary, "worktree", "move", str(self.target.path), str(destination),
                                     timeout=probe.WAIT)
                self.assertEqual(index.read().hex(), before["index"])
        self.assertFalse(self.target.path.exists())
        backlink = self.target.git_dir / "gitdir"
        self.assertEqual(backlink.read_text().strip(), str(destination / ".git"))
        self.assertEqual((destination / ".git").read_bytes(), self.target.registration[0][1])
        moved = baseline.checkout(destination)
        self.assertEqual(moved.git_dir, self.target.git_dir)
        self.assertFalse((moved.git_dir / "index.lock").exists())
        self.assert_only_metadata_changes(before, baseline.snapshot(moved), {str(backlink.relative_to(moved.common_dir))})

    def test_target_is_protected_but_other_worktree_can_stage(self):
        baseline.fixture_git(self.target, "branch", "same-tip", self.parent)
        before = baseline.snapshot(self.target)
        with probe.observe(self.fixture, 0) as (branch, parent, index):
            self.assertEqual((branch, parent), (self.branch, self.parent))
            # Same OID, different branch: comparing only the parent would miss the switch.
            with self.assertRaisesRegex(RuntimeError, r"HEAD\.lock"):
                baseline.fixture_git(self.target, "symbolic-ref", "HEAD", "refs/heads/same-tip", timeout=probe.WAIT)
            with self.assertRaisesRegex(RuntimeError, r"feature-a\.lock"):
                baseline.fixture_git(self.target, "update-ref", self.branch, parent, parent, timeout=probe.WAIT)
            with self.assertRaisesRegex(RuntimeError, r"index\.lock"):
                baseline.fixture_git(self.target, "add", "--", "unrelated.txt", timeout=probe.WAIT)
            other_before = (self.other.git_dir / "index").read_bytes()
            baseline.fixture_git(self.other, "add", "--", "unrelated.txt", timeout=probe.WAIT)
            self.assertNotEqual((self.other.git_dir / "index").read_bytes(), other_before)
            self.assertEqual(index.read().hex(), before["index"])
        self.assertFalse((self.target.git_dir / "index.lock").exists())
        blob = baseline.fixture_git(self.other, "hash-object", "--", "unrelated.txt").strip()
        self.assertEqual(baseline.fixture_git(self.other, "rev-parse", ":unrelated.txt").strip(), blob)
        self.assert_only_metadata_changes(before, baseline.snapshot(self.target), {
            str((self.other.git_dir / "index").relative_to(self.target.common_dir)), f"objects/{blob[:2]}/{blob[2:]}",
        })


if __name__ == "__main__":
    unittest.main()
