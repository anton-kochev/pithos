"""WT-03 learning checks, using only newly generated synthetic Git repositories."""
from concurrent.futures import ThreadPoolExecutor
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import host_baseline as baseline
import private_staging as staging
from selected_staging import materialize, pin


class PrivateStagingTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="pithos-private-staging-")
        self.addCleanup(temp.cleanup)
        self.fixture = baseline.prepare(Path(temp.name))

    def states(self):
        return {repo.path.name: baseline.snapshot(repo) for repo in
                (self.fixture.primary, self.fixture.ordinary, *self.fixture.linked)}

    def test_private_view_preserves_partial_staging_and_source_objects(self):
        source = self.fixture.linked[0]
        tree = baseline.fixture_git(source, "write-tree").strip()
        before = self.states()
        private = staging.capture(self.fixture, 0)
        state = baseline.snapshot(private)
        baseline.unchanged(before[source.path.name], state,
                           ("branch", "head", "staged", "index_flags", "cached_diff", "diff", "status", "files"))
        self.assertEqual(baseline.fixture_git(private, "write-tree").strip(), tree)
        self.assertNotEqual(private.git_dir, source.git_dir)
        self.assertNotEqual(private.common_dir, source.common_dir)
        for obj in (source.common_dir / "objects").rglob("*"):
            if obj.is_file():
                copy = private.common_dir / "objects" / obj.relative_to(source.common_dir / "objects")
                self.assertEqual(obj.read_bytes(), copy.read_bytes())
                self.assertNotEqual(baseline.identity(obj), baseline.identity(copy))
        baseline.fixture_git(private, "add", "--", "plain.txt")
        self.assertNotEqual(baseline.fixture_git(private, "write-tree").strip(), tree)
        self.assertEqual(self.states(), before)

    def test_private_view_works_without_the_common_repository_visible(self):
        source = self.fixture.linked[0]
        before = self.states()
        private = staging.capture(self.fixture, 0)
        initial = baseline.snapshot(private)
        common = source.common_dir
        hidden = self.fixture.root / "temporarily-hidden-common"
        common.rename(hidden)
        try:
            self.assertFalse(source.git_dir.exists())
            self.assertEqual(baseline.snapshot(private), initial)
            self.assertIn("approved first line", baseline.fixture_git(private, "show", ":plain.txt"))
            tree = baseline.fixture_git(private, "write-tree").strip()
            baseline.fixture_git(private, "add", "--", "plain.txt")
            self.assertNotEqual(baseline.fixture_git(private, "write-tree").strip(), tree)
        finally:
            hidden.rename(common)
        self.assertEqual(self.states(), before)

    def test_two_private_indexes_and_object_stores_remain_independent(self):
        first, second = self.fixture.linked
        before = self.states()
        left = staging.capture(self.fixture, 0)
        right = staging.capture(self.fixture, 1)
        initial = baseline.fixture_git(left, "write-tree").strip()

        def stage(repo, name):
            baseline.fixture_git(repo, "add", "--", name)
            return baseline.fixture_git(repo, "write-tree").strip()

        with ThreadPoolExecutor(max_workers=2) as executor:
            a = executor.submit(stage, left, "plain.txt")
            b = executor.submit(stage, right, "unrelated.txt")
            trees = [a.result(), b.result()]
        self.assertNotEqual(trees[0], trees[1])
        self.assertNotIn(initial, trees)
        self.assertEqual(self.states(), before)
        self.assertEqual(baseline.fixture_git(left, "write-tree").strip(), trees[0])
        left_before = baseline.snapshot(left)
        right_before = baseline.snapshot(right)
        # A normal staging operation in the other actual fixture does not alter either private index.
        baseline.fixture_git(second, "add", "--", "plain.txt")
        self.assertEqual(baseline.snapshot(left), left_before)
        self.assertEqual(baseline.snapshot(right), right_before)
        self.assertEqual(baseline.snapshot(first)["index"], before[first.path.name]["index"])

    def test_refuses_changed_registration_before_creating_private_metadata(self):
        first, second = self.fixture.linked
        common_before = baseline.metadata(self.fixture.primary)
        pointer = first.path / ".git"
        pointer.write_bytes((second.path / ".git").read_bytes())
        with self.assertRaisesRegex(RuntimeError, "registration changed"):
            staging.capture(self.fixture, 0)
        self.assertEqual(baseline.metadata(self.fixture.primary), common_before)
        self.assertEqual(list(self.fixture.root.glob("private-stage-*")), [])

    def test_refuses_capture_when_other_fixture_index_changes_during_copy(self):
        first, second = self.fixture.linked
        first_index = (first.git_dir / "index").read_bytes()
        second_before = baseline.snapshot(second)["staged"]
        copy_file = staging.shutil.copy2

        def copy_then_stage(source, destination):
            result = copy_file(source, destination)
            if Path(source) == first.git_dir / "index":
                baseline.fixture_git(second, "add", "--", "unrelated.txt")
            return result

        with patch.object(staging.shutil, "copy2", side_effect=copy_then_stage):
            with self.assertRaisesRegex(RuntimeError, "metadata"):
                staging.capture(self.fixture, 0)
        self.assertEqual((first.git_dir / "index").read_bytes(), first_index)
        self.assertNotEqual(baseline.snapshot(second)["staged"], second_before)
        self.assertEqual(list(self.fixture.root.glob("private-stage-*")), [])

    def test_selected_import_with_missing_index_blob_discards_only_private_scratch(self):
        target = self.fixture.linked[0]
        selected = pin(self.fixture, 0)
        oid = baseline.fixture_git(target, "rev-parse", ":plain.txt").strip()
        loose = target.common_dir / "objects" / oid[:2] / oid[2:]
        held = self.fixture.root / "held-fixture-blob"
        loose.rename(held)
        try:
            without_blob = baseline.metadata(target)
            with self.assertRaisesRegex(RuntimeError, r"Fixture Git .* failed"):
                materialize(self.fixture, selected)
            self.assertEqual(list(self.fixture.root.glob("selected-stage-*")), [])
            self.assertEqual(baseline.metadata(target), without_blob)
        finally:
            held.rename(loose)

    def test_selected_import_refuses_a_changed_target_without_repair(self):
        target = self.fixture.linked[0]
        selected = pin(self.fixture, 0)
        baseline.fixture_git(target, "add", "--", "plain.txt")
        changed = self.states()
        with self.assertRaisesRegex(RuntimeError, "Selected fixture state changed"):
            materialize(self.fixture, selected)
        self.assertEqual(self.states(), changed)
        self.assertEqual(list(self.fixture.root.glob("selected-stage-*")), [])

    def test_selected_import_keeps_partial_staging_but_excludes_sibling_only_objects(self):
        target, sibling = self.fixture.linked
        tree = baseline.fixture_git(target, "write-tree").strip()
        baseline.fixture_git(self.fixture.primary, "repack", "-ad")
        before_pin = self.states()
        selected = pin(self.fixture, 0)
        self.assertEqual(self.states(), before_pin)
        (sibling.path / "sibling-only").write_text("belongs only to the sibling index\n")
        baseline.fixture_git(sibling, "add", "--", "sibling-only")
        other_blob = baseline.fixture_git(sibling, "rev-parse", ":sibling-only").strip()
        before_import = self.states()
        private = materialize(self.fixture, selected)
        common = target.common_dir
        hidden = self.fixture.root / "hidden-during-private-check"
        common.rename(hidden)
        try:
            baseline.fixture_git(private, "fsck", "--full", "--no-reflogs")
            baseline.unchanged(before_import[target.path.name], baseline.snapshot(private),
                               ("branch", "head", "index", "staged", "index_flags", "status", "diff", "cached_diff", "files"))
            self.assertEqual(baseline.fixture_git(private, "write-tree").strip(), tree)
            objects = baseline.fixture_git(private, "cat-file", "--batch-all-objects", "--batch-check=%(objectname)").splitlines()
            self.assertNotIn(other_blob, objects)
            self.assertIn(baseline.fixture_git(private, "rev-parse", ":plain.txt").strip(), objects)
            baseline.fixture_git(private, "add", "--", "plain.txt")
            self.assertNotEqual(baseline.fixture_git(private, "write-tree").strip(), tree)
        finally:
            hidden.rename(common)
        self.assertEqual(self.states(), before_import)

    def test_committed_history_and_staged_only_blob_survive_private_pack_copy(self):
        source = self.fixture.linked[0]
        baseline.fixture_git(self.fixture.primary, "repack", "-a", "-d")
        self.assertTrue(list((source.common_dir / "objects/pack").glob("*.pack")))
        before = self.states()
        staged = baseline.fixture_git(source, "rev-parse", ":plain.txt").strip()
        parent_blob = baseline.fixture_git(source, "rev-parse", "HEAD:plain.txt").strip()
        self.assertNotEqual(staged, parent_blob)
        private = staging.capture(self.fixture, 0)
        self.assertEqual(baseline.fixture_git(private, "show", "HEAD:plain.txt"), baseline.SAMPLE)
        self.assertIn("approved first line", baseline.fixture_git(private, "cat-file", "blob", staged))
        baseline.fixture_git(private, "fsck", "--full", "--no-reflogs")
        self.assertEqual(self.states(), before)


if __name__ == "__main__":
    unittest.main()
