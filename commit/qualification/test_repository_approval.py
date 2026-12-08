"""Remembered read permission, in a disposable host-private registry only."""
import fcntl
import json
import os
import shutil
import stat
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import host_baseline as baseline
import repository_approval as approvals


class RepositoryApprovalTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="pithos-remembered-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve(strict=True)
        self.store = self.root / "host-private"
        self.store.mkdir(mode=0o700)
        sources = self.root / "sources"
        sources.mkdir()
        fixture = baseline.prepare(sources)
        self.other = fixture.ordinary.path
        self.primary = fixture.primary.path
        self.a, self.b = fixture.linked

    def call(self, operation, path, *, umask=-1):
        # Each operation runs in a fresh process. Nothing from enrollment can
        # leak into lookup via globals, cwd, or inherited open descriptors.
        code = ('import sys; from pathlib import Path; sys.path.insert(0,sys.argv[1]); '
                'import repository_approval as a; '
                'print(getattr(a,sys.argv[2])(Path(sys.argv[3]),Path(sys.argv[4])))')
        return subprocess.run([sys.executable, '-IB', '-c', code, str(Path(__file__).resolve().parent),
                               operation, str(self.store), str(path)], cwd=self.root, text=True,
                              capture_output=True, timeout=10, umask=umask)

    def test_shared_git_grant_covers_current_and_future_worktrees_not_other_repos(self):
        def lookup(path):
            return self.call('identify_shared_git', path)
        approvals.remember(self.store, self.primary)
        self.assertNotEqual(lookup(self.a.path).returncode, 0, 'old private grant must not authorize a writable mount')
        self.store = self.root / 'shared-permissions'
        self.store.mkdir(mode=0o700)
        result = self.call('remember_shared_git', self.primary)
        self.assertEqual(result.returncode, 0, result.stderr)
        future = self.root / 'future'
        other = self.root / 'other-linked'
        for primary, linked in [(self.primary, future), (self.other, other)]:
            baseline.git(primary, 'worktree', 'add', '--quiet', '-b', 'later', str(linked))
        for linked in (self.a.path, self.b.path, future):
            result = lookup(linked)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), str(self.primary / '.git'))
        self.assertNotEqual(lookup(other).returncode, 0)
        approvals.forget(self.store, self.primary)
        self.assertNotEqual(lookup(future).returncode, 0)

    def test_revocation_works_without_the_original_checkout_and_survives_restart(self):
        approvals.remember(self.store, self.primary)
        self.primary.rename(self.root / 'removed-primary')
        result = self.call('forget', self.primary)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(list(self.store.iterdir()))
        denied = self.call('identify', self.a.path)
        self.assertNotEqual(denied.returncode, 0)
        self.assertIn('not approved', denied.stderr)

    def test_matching_forward_record_cannot_choose_between_two_enrolled_repositories(self):
        other_work = self.root / 'third'
        baseline.git(self.other, 'worktree', 'add', '--quiet', '-b', 'third', str(other_work))
        other_admin = baseline.checkout(other_work).git_dir
        for path in (self.primary, self.other):
            approvals.remember(self.store, path)
        self.assertEqual(approvals.identify(self.store, other_work), other_admin)
        (other_admin / 'gitdir').write_bytes((self.a.git_dir / 'gitdir').read_bytes())
        with self.assertRaises(approvals.Refused):
            approvals.identify(self.store, self.a.path)
        approvals.forget(self.store, self.other)
        self.assertEqual(approvals.identify(self.store, self.a.path), self.a.git_dir)

    def test_replacing_primary_or_common_requires_explicit_forget_and_reenrollment(self):
        approvals.remember(self.store, self.primary)
        changed = self.root / 'saved'
        self.primary.rename(changed)
        self.primary.mkdir()
        (changed / '.git').rename(self.primary / '.git')
        with self.assertRaisesRegex(approvals.Refused, 'identity changed'):
            approvals.identify(self.store, self.a.path)
        with self.assertRaisesRegex(approvals.Refused, 'forget'):
            approvals.remember(self.store, self.primary)
        approvals.forget(self.store, self.primary)
        approvals.remember(self.store, self.primary)
        self.assertEqual(approvals.identify(self.store, self.a.path), self.a.git_dir)
        common = self.primary / '.git'
        common.rename(changed / '.git')
        shutil.copytree(changed / '.git', common)
        with self.assertRaisesRegex(approvals.Refused, 'identity changed'):
            approvals.identify(self.store, self.a.path)

    def test_busy_or_full_store_cannot_add_or_resurrect_a_grant(self):
        approvals.remember(self.store, self.primary)
        fd = os.open(self.store, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(fd, fcntl.LOCK_SH)
            with self.assertRaises(approvals.Refused):
                approvals.forget(self.store, self.primary)
        finally:
            os.close(fd)
        with patch.object(approvals, 'MAX_APPROVALS', 1):
            with self.assertRaisesRegex(approvals.Refused, 'full'):
                approvals.remember(self.store, self.other)
            self.assertEqual(approvals.identify(self.store, self.a.path), self.a.git_dir)

    def test_persistent_identity_needs_creation_evidence_not_just_inode_numbers(self):
        approvals.remember(self.store, self.primary)
        record = next(self.store.iterdir())
        data = json.loads(record.read_bytes())
        stamp = data['git_id']
        self.assertEqual(len(stamp), 3, 'a reused device/inode pair is not enough')
        # Same dev/ino but a different recorded birth: lookup must not refresh it.
        stamp[2] = data['root_id'][2] + '0'
        changed = json.dumps(data, sort_keys=True).encode()
        record.write_bytes(changed)
        with self.assertRaises(approvals.Refused):
            approvals.identify(self.store, self.a.path)
        self.assertEqual(record.read_bytes(), changed)

    def test_cannot_enroll_linked_or_indirect_or_shared_metadata(self):
        with self.assertRaises(approvals.Refused):
            approvals.remember(self.store, self.a.path)
        common = self.primary / '.git'
        (common / 'commondir').write_bytes(b'elsewhere\n')
        with self.assertRaises(approvals.Refused):
            approvals.remember(self.store, self.primary)
        (common / 'commondir').unlink()
        common.chmod(0o777)
        with self.assertRaises(approvals.Refused):
            approvals.remember(self.store, self.primary)
        self.assertFalse(list(self.store.iterdir()))

    def test_unsafe_registry_state_or_overlap_never_grants_access(self):
        approvals.remember(self.store, self.primary)
        entry = next(self.store.iterdir())
        original = entry.read_bytes()
        outside = self.root / 'saved-record'
        entry.rename(outside)
        entry.symlink_to(outside)
        with self.assertRaises(approvals.Refused):
            approvals.identify(self.store, self.a.path)
        self.assertEqual(outside.read_bytes(), original)
        entry.unlink()
        outside.rename(entry)
        for contents in (b'{', original + b' ', b'x' * 4097):
            entry.write_bytes(contents)
            with self.assertRaises(approvals.Refused):
                approvals.identify(self.store, self.a.path)
            self.assertEqual(entry.read_bytes(), contents)
        entry.write_bytes(original)
        for directory in (self.primary, self.a.path):
            nested = directory / 'approvals'
            nested.mkdir(mode=0o700)
            with self.assertRaisesRegex(approvals.Refused, 'overlap'):
                (approvals.remember if directory == self.primary else approvals.identify)(nested, directory)
        self.store.chmod(0o755)
        with self.assertRaises(approvals.Refused):
            approvals.identify(self.store, self.a.path)

    def test_invalid_identity_in_a_record_is_refused_before_opening_its_path(self):
        approvals.remember(self.store, self.primary)
        entry = next(self.store.iterdir())
        data = json.loads(entry.read_bytes())
        data['git_id'] = None
        entry.write_bytes(json.dumps(data, sort_keys=True).encode())
        with patch.object(approvals, 'trusted_directory', wraps=approvals.trusted_directory) as opened:
            with self.assertRaises(approvals.Refused):
                approvals.identify(self.store, self.a.path)
        self.assertNotIn(self.primary, [call.args[1] for call in opened.call_args_list])

    def test_lookup_refuses_a_same_tip_sibling_without_refreshing_the_grant(self):
        approvals.remember(self.store, self.primary)
        entry = next(self.store.iterdir())
        original = entry.read_bytes()
        (self.a.path / '.git').write_bytes((self.b.path / '.git').read_bytes())
        with self.assertRaisesRegex(approvals.Refused, 'back to the selected checkout'):
            approvals.identify(self.store, self.a.path)
        self.assertEqual(entry.read_bytes(), original)
        self.assertEqual(approvals.identify(self.store, self.b.path), self.b.git_dir)

    def test_forget_must_not_remove_a_checkout_local_file(self):
        nested = self.primary / 'apparently-private'
        self.store.rename(nested)
        named = nested / approvals.key(self.primary)
        named.write_bytes(b'leave checkout data alone')
        with self.assertRaisesRegex(approvals.Refused, 'overlap'):
            approvals.forget(nested, self.primary)
        self.assertEqual(named.read_bytes(), b'leave checkout data alone')

    def test_later_worktree_recognized_without_refresh_after_normal_git_activity(self):
        approvals.remember(self.store, self.other)
        entry = next(self.store.iterdir())
        before = (entry.read_bytes(), entry.stat().st_mtime_ns)
        future = self.root / 'new-worktree'
        baseline.git(self.other, 'worktree', 'add', '--quiet', '-b', 'later', str(future))
        baseline.git(self.other, 'add', '--', 'plain.txt')
        self.assertEqual(approvals.identify(self.store, future), baseline.checkout(future).git_dir)
        self.assertEqual((entry.read_bytes(), entry.stat().st_mtime_ns), before)

    def test_failed_directory_sync_does_not_leave_a_live_grant_after_refusal(self):
        sync = os.fsync
        failures = [True]
        def fail_first_directory(fd):
            if stat.S_ISDIR(os.fstat(fd).st_mode) and failures:
                failures.pop()
                raise OSError('fixture: directory sync failed')
            sync(fd)
        with patch.object(approvals.os, 'fsync', side_effect=fail_first_directory):
            with self.assertRaises(approvals.Refused):
                approvals.remember(self.store, self.primary)
        denied = self.call('identify', self.a.path)
        self.assertNotEqual(denied.returncode, 0)
        self.assertIn('not approved', denied.stderr)
        self.assertFalse(list(self.store.iterdir()))

    def test_unconfirmed_directory_updates_are_reported_as_uncertain(self):
        sync = os.fsync

        def fail_directories(fd):
            if stat.S_ISDIR(os.fstat(fd).st_mode):
                raise OSError('fixture: directory not durable')
            sync(fd)

        with patch.object(approvals.os, 'fsync', side_effect=fail_directories):
            with self.assertRaises(approvals.UpdateUncertain):
                approvals.remember(self.store, self.primary)
        self.assertFalse(list(self.store.iterdir()))  # live state, not crash-durability proof
        approvals.remember(self.store, self.primary)
        with patch.object(approvals.os, 'fsync', side_effect=fail_directories):
            with self.assertRaises(approvals.UpdateUncertain):
                approvals.forget(self.store, self.primary)

    def test_lost_primary_structure_refuses_without_refreshing_or_repairing(self):
        approvals.remember(self.store, self.primary)
        for name in ('objects', 'refs', 'HEAD'):
            with self.subTest(name=name):
                original = self.primary / '.git' / name
                saved = self.root / 'saved-entry'
                original.rename(saved)
                try:
                    with self.assertRaises(approvals.Refused):
                        approvals.identify(self.store, self.a.path)
                    self.assertFalse(original.exists())
                finally:
                    saved.rename(original)

    def test_restrictive_umask_publishes_only_a_usable_private_record(self):
        child = self.call('remember', self.primary, umask=0o377)
        self.assertEqual(child.returncode, 0, child.stderr)
        self.assertEqual(stat.S_IMODE(next(self.store.iterdir()).stat().st_mode), 0o600)
        self.assertEqual(approvals.identify(self.store, self.a.path), self.a.git_dir)

    def test_one_host_enrollment_identifies_both_worktrees_across_processes(self):
        saved = self.call('remember', self.primary)
        self.assertEqual(saved.returncode, 0, saved.stderr)
        for checkout in (self.a, self.b):
            child = self.call('identify', checkout.path)
            self.assertEqual(child.returncode, 0, child.stderr)
            self.assertEqual(child.stdout.rstrip('\n'), str(checkout.git_dir))


if __name__ == '__main__':
    unittest.main()
