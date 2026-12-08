"""Read-only registration checks in disposable real linked worktrees."""
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch

import host_baseline as baseline
import host_registration as registration


class HostRegistrationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="pithos-registration-")
        self.addCleanup(temp.cleanup)
        self.fixture = baseline.prepare(Path(temp.name))
        self.target, self.sibling = self.fixture.linked
        # Setup created these two host paths. Do not obtain either from rev-parse
        # or the generated Checkout's cached git_dir / registration fields.
        self.common = self.fixture.primary.path / ".git"

    def file_state(self):
        # Do not use Git to measure a checkout whose registration is no longer valid.
        root = self.fixture.root
        state = {}
        for path in root.rglob("*"):
            mode = path.lstat().st_mode
            payload = None
            if stat.S_ISREG(mode):
                payload = path.read_bytes()
            elif stat.S_ISLNK(mode):
                payload = os.readlink(path)
            state[path.relative_to(root)] = (mode, payload)
        return state

    def test_refuses_same_tip_sibling_without_changing_either_checkout(self):
        tips = [baseline.fixture_git(repo, "rev-parse", "HEAD") for repo in self.fixture.linked]
        self.assertEqual(*tips)
        self.assertNotEqual(self.target.git_dir, self.sibling.git_dir)
        (self.target.path / ".git").write_bytes((self.sibling.path / ".git").read_bytes())
        script = self.sibling.path / "untracked-script"
        script.write_bytes(b"not executed\n")
        script.chmod(0o755)
        link = self.target.path / "untracked-link"
        link.symlink_to("scratch.txt")
        before = self.file_state()
        self.assertEqual(before[script.relative_to(self.fixture.root)], (stat.S_IFREG | 0o755, b"not executed\n"))
        self.assertEqual(before[link.relative_to(self.fixture.root)], (link.lstat().st_mode, "scratch.txt"))
        with registration.host_selection(self.target.path, self.common) as selected:
            with self.assertRaisesRegex(registration.Refused, "back to the selected checkout"):
                selected.verify()
        self.assertEqual(self.file_state(), before)

    def test_requires_default_commondir_at_the_registered_admin_directory(self):
        (self.target.git_dir / "commondir").write_bytes(b"../../other\n")
        before = self.file_state()
        with registration.host_selection(self.target.path, self.common) as selected:
            with self.assertRaisesRegex(registration.Refused, "commondir"):
                selected.verify()
        self.assertEqual(self.file_state(), before)

    def test_refuses_replaced_host_directory_even_if_old_handles_still_match(self):
        for path in (self.target.path, self.common):
            with self.subTest(path=path), registration.host_selection(self.target.path, self.common) as selected:
                saved = path.with_name(path.name + "-original")
                path.rename(saved)
                path.mkdir()
                try:
                    with self.assertRaisesRegex(registration.Refused, "host directory changed"):
                        selected.verify()
                    self.assertEqual(list(path.iterdir()), [])
                finally:
                    path.rmdir()
                    saved.rename(path)

    def test_refuses_two_host_registrations_for_the_same_checkout(self):
        # A stale entry makes the reverse lookup ambiguous, even if the pointer
        # happens to name one of the two admins that point back to this checkout.
        (self.sibling.git_dir / "gitdir").write_bytes((self.target.git_dir / "gitdir").read_bytes())
        before = self.file_state()
        with registration.host_selection(self.target.path, self.common) as selected:
            with self.assertRaisesRegex(registration.Refused, "ambiguous"):
                selected.verify()
        self.assertEqual(self.file_state(), before)

    def test_selection_rejects_overlapping_checkout_and_repository_roots(self):
        nested = self.target.path / "nested" / ".git"
        nested.mkdir(parents=True)
        for path, common in ((self.target.path, nested), (self.target.git_dir, self.common),
                             (self.fixture.primary.path, self.common)):
            with self.subTest(path=path, common=common), self.assertRaisesRegex(registration.Refused, "overlap"):
                with registration.host_selection(path, common):
                    self.fail("unsupported layout reached registration inspection")

    def test_no_discovery_fallback_when_a_registration_file_is_missing_or_symlinked(self):
        for path in (self.target.path / ".git", self.target.git_dir / "gitdir", self.target.git_dir / "commondir",
                     self.target.git_dir, self.common / "worktrees"):
            with self.subTest(path=path), registration.host_selection(self.target.path, self.common) as selected:
                saved = self.fixture.root / "held-registration"
                path.rename(saved)
                try:
                    with self.assertRaises(registration.Refused):
                        selected.verify()
                    path.symlink_to(saved)
                    with self.assertRaises(registration.Refused):
                        selected.verify()
                    self.assertTrue(path.is_symlink())
                finally:
                    if path.is_symlink():
                        path.unlink()
                    saved.rename(path)

    def test_does_not_discover_another_repository_from_a_valid_pointer(self):
        other = self.fixture.ordinary.path
        baseline.git(other, "worktree", "add", "--quiet", "-b", "other", str(self.fixture.root / "other-wt"))
        with registration.host_selection(self.target.path, other / ".git") as selected:
            with self.assertRaisesRegex(registration.Refused, "back to the selected checkout"):
                selected.verify()

    def test_refuses_when_reverse_lookup_cannot_finish_within_its_entry_limit(self):
        with registration.host_selection(self.target.path, self.common) as selected:
            with patch.object(registration, "MAX_REGISTRATIONS", 1):
                with self.assertRaisesRegex(registration.Refused, "too many registrations"):
                    selected.verify()

    def test_refuses_unrecognized_sibling_backlink_without_resolving_it(self):
        path = self.sibling.git_dir / "gitdir"
        for value in (b"../other/.git\n", b"/some/../other/.git\n", b"/other/.git\n/extra\n", b"/other/.git\0\n"):
            with self.subTest(value=value), registration.host_selection(self.target.path, self.common) as selected:
                path.write_bytes(value)
                with self.assertRaisesRegex(registration.Refused, "unsupported reverse record"):
                    selected.verify()

    def test_refuses_line_breaks_in_the_admin_path_even_if_records_match(self):
        admin = self.target.git_dir
        for suffix in ("\r", "\n"):
            with self.subTest(suffix=suffix):
                unsupported = admin.with_name(admin.name + suffix)
                admin.rename(unsupported)
                try:
                    (self.target.path / ".git").write_bytes(b"gitdir: " + os.fsencode(unsupported) + b"\n")
                    with registration.host_selection(self.target.path, self.common) as selected:
                        with self.assertRaisesRegex(registration.Refused, "forward record"):
                            selected.verify()
                finally:
                    unsupported.rename(admin)

    def test_selects_each_registered_checkout_by_its_two_host_roots(self):
        # Git keeps the old admin name on move; it need not match the checkout basename.
        moved = self.fixture.root / "renamed target"
        baseline.git(self.fixture.primary.path, "worktree", "move", str(self.target.path), str(moved))
        for path, expected in ((moved, self.target.git_dir), (self.sibling.path, self.sibling.git_dir)):
            with self.subTest(path=path), registration.host_selection(path, self.common) as selected:
                self.assertEqual(selected.verify(), expected)


if __name__ == "__main__":
    unittest.main()
