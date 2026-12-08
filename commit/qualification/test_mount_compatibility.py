"""Point-in-time checks over host-selected, settled bind sources. No Docker or mounts."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import host_baseline as baseline
import mount_compatibility as mounts
import repository_approval as approvals


class MountCompatibilityTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='pithos-mount-check-')
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve(strict=True)
        self.store = self.root / 'host-private' / 'approvals'
        self.store.parent.mkdir(mode=0o700)
        self.store.mkdir(mode=0o700)
        sources = self.root / 'checkouts'
        sources.mkdir()
        fixture = baseline.prepare(sources)
        self.primary = fixture.primary.path
        self.a, self.b = fixture.linked
        self.other = fixture.ordinary.path

    def test_primary_common_or_registration_bind_conflicts_in_both_orders(self):
        common = self.primary / '.git'
        for already_enrolled in (False, True):
            if already_enrolled:
                approvals.remember(self.store, self.primary)
            before = {p.name: p.read_bytes() for p in self.store.iterdir()}
            for source in (self.primary, self.primary.parent, common, common / 'worktrees',
                           self.b.git_dir, self.b.git_dir / 'gitdir'):
                with self.subTest(source=source, enrolled=already_enrolled):
                    # Even a disjoint workspace is unsafe if its other bind overlaps.
                    with self.assertRaisesRegex(approvals.Refused, 'common Git metadata'):
                        mounts.check(self.store, (self.a.path, source),
                                     enrolling=None if already_enrolled else self.primary)
                    self.assertEqual({p.name: p.read_bytes() for p in self.store.iterdir()}, before)

    def test_refuses_registry_binds_before_opening_the_grant_store(self):
        with patch.object(approvals, 'registry', side_effect=AssertionError('opened exposed registry')):
            with self.assertRaisesRegex(approvals.Refused, 'approval store'):
                mounts.check(self.store, (self.store.parent,), enrolling=self.primary)
        approvals.remember(self.store, self.primary)
        record = next(self.store.iterdir())
        for path in (self.store, self.store.parent, record):
            with self.subTest(path=path), patch.object(approvals, 'registry', side_effect=AssertionError()):
                with self.assertRaisesRegex(approvals.Refused, 'approval store'):
                    mounts.check(self.store, (self.b.path, path))
        adjacent = self.store.with_name(self.store.name + '-other')
        adjacent.mkdir()
        mounts.check(self.store, (adjacent,))

    def test_missing_inventory_or_unverifiable_source_is_not_an_empty_bind_set(self):
        maybe = self.root / 'absent'
        alias = self.root / 'alias'
        alias.symlink_to(self.primary, target_is_directory=True)
        hardlink = self.root / 'hardlink'
        os.link(self.other / 'plain.txt', hardlink)
        for inventory in (None, iter((self.a.path,)), (maybe,), (alias / '.git',),
                          (hardlink,), (Path('relative'),), (self.a.path / '..' / self.a.path.name,)):
            with self.subTest(inventory=inventory):
                with self.assertRaises(approvals.Refused):
                    mounts.check(self.store, inventory, enrolling=self.primary)
        self.assertEqual(list(self.store.iterdir()), [])

    def test_all_enrollments_and_both_outstanding_and_proposed_binds_count(self):
        approvals.remember(self.store, self.primary)
        approvals.remember(self.store, self.other)
        extra = self.other / '.git' / 'HEAD'
        # A proposed auxiliary file matters even when the new workspace is disjoint.
        with self.assertRaisesRegex(approvals.Refused, 'common Git metadata'):
            mounts.check(self.store, (self.a.path,), proposed=(self.b.path, extra))
        # The same source, already reserved but not running, is still outstanding.
        with self.assertRaisesRegex(approvals.Refused, 'common Git metadata'):
            mounts.check(self.store, (extra,), proposed=(self.b.path,))
        with self.assertRaises(approvals.Refused):
            mounts.check(self.store, None, proposed=(self.a.path,))
        mounts.check(self.store, (self.a.path,), proposed=(self.b.path,))

    def test_a_replacement_common_is_not_a_compatible_enrolled_root(self):
        approvals.remember(self.store, self.primary)
        record = next(self.store.iterdir())
        original = record.read_bytes()
        common = self.primary / '.git'
        common.rename(self.root / 'saved-common')
        common.mkdir()
        with self.assertRaisesRegex(approvals.Refused, 'identity changed'):
            mounts.check(self.store, (), proposed=(self.b.path,))
        self.assertEqual(list(common.iterdir()), [])
        self.assertEqual(record.read_bytes(), original)

    def test_separate_clean_preflights_are_not_a_joint_admission(self):
        # Both observe the same initial world; neither reserves its proposed change.
        mounts.check(self.store, (), proposed=(self.primary,))
        mounts.check(self.store, (), enrolling=self.primary)
        with self.assertRaisesRegex(approvals.Refused, 'common Git metadata'):
            mounts.check(self.store, (self.primary,), enrolling=self.primary)
        self.assertEqual(list(self.store.iterdir()), [])

    def test_sibling_worktree_binds_are_compatible_before_and_after_enrollment(self):
        docs = self.primary / 'docs'
        docs.mkdir()
        binds = (self.a.path, self.b.path, self.other, docs)
        mounts.check(self.store, binds, enrolling=self.primary)
        self.assertEqual(list(self.store.iterdir()), [])
        approvals.remember(self.store, self.primary)
        mounts.check(self.store, binds)
        self.assertEqual(approvals.identify(self.store, self.b.path), self.b.git_dir)


if __name__ == '__main__':
    unittest.main()
