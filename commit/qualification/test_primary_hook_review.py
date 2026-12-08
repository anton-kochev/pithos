"""One *simulated* host review, then real Git hooks on a disposable private copy.

No CLI inputs, real repository hooks, host publisher, or Pi confirmation.
"""
from contextlib import ExitStack
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import Mock

import host_baseline as base
import host_review
import repository_approval as grants
import selected_staging as selected


MESSAGE = 'test: check private primary policy\n\nKeep the partial hunk.\n'
HOOKS = ('pre-commit', 'prepare-commit-msg', 'commit-msg', 'post-commit')


class PrimaryHookReviewTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='pithos-primary-policy-')
        self.addCleanup(temp.cleanup)
        self.fixture = base.prepare(Path(temp.name))
        self.source = self.fixture.primary
        self.store = self.fixture.root / 'remembered'
        self.store.mkdir(mode=0o700)
        grants.remember(self.store, self.source.path)
        plain = self.source.path / 'plain.txt'
        partial = base.SAMPLE.replace('original first line', 'primary policy fixture first line')
        plain.write_text(partial)
        base.fixture_git(self.source, 'add', '--', 'plain.txt')
        self.tree = base.fixture_git(self.source, 'write-tree').strip()
        plain.write_text(partial.replace('original last line', 'primary unstaged last line'))
        (self.source.path / 'unrelated.txt').write_text('unrelated unstaged edit\n')
        self.sources = (self.source, *self.fixture.linked, self.fixture.ordinary)
        self.anchor = self.capture()
        self.control = selected.materialize(self.fixture, self.anchor)
        private = selected.materialize(self.fixture, self.anchor).git_dir.parent
        # Only working files, not .git. Never execute against the source.
        for name in base.working_files(self.source):
            shutil.copyfile(base.regular_file(self.source.path / name), private / name)
        self.private = base.checkout(private)
        # Git diff may refresh cached stat data for the newly copied working files.
        # Do that before the first before/after comparison, not inside it.
        base.fixture_git(self.private, 'diff', '--binary')
        self.log = self.private.git_dir / 'hook-order'
        self.install_hooks({})

    def install_hooks(self, changes):
        # Install identical known scripts from test literals, not by executing or
        # copying an arbitrary checkout's hook. Only the private copy runs them.
        for repo in (self.source, self.private):
            hooks = repo.git_dir / 'hooks'
            hooks.mkdir(exist_ok=True)
            for name in HOOKS:
                path = hooks / name
                path.write_text(f'#!/bin/sh\nset -eu\nprintf "%s\\n" {name} >> .git/hook-order\n' + changes.get(name, ''))
                path.chmod(0o700)
        self.policy = self.hook_files(self.source)
        self.assertEqual(self.hook_files(self.private), self.policy)
        self.before = [base.snapshot(repo) for repo in self.sources]

    @staticmethod
    def hook_files(repo):
        return {k: v for k, v in base.metadata(repo).items() if k.startswith('hooks/')}

    def same_policy(self):
        return self.hook_files(self.source) == self.policy == self.hook_files(self.private)

    def private_commit(self):
        # Unlike inspection in host_baseline.py, this ONE invocation must run
        # normal Git policy. Its cwd, Git metadata and hooks are test-owned.
        repo = self.private
        self.assertEqual(repo.git_dir, repo.path / '.git')
        self.assertEqual(repo.path.parent, self.fixture.root)
        self.assertTrue(repo.path.name.startswith('selected-stage-'))
        return subprocess.run([base.GIT_EXECUTABLE, '-c', 'user.name=Fixture', '-c', 'user.email=test@example.invalid',
                               'commit', '--cleanup=verbatim', '-m', MESSAGE], cwd=repo.path,
                              env={'PATH': '/usr/bin:/bin', 'LC_ALL': 'C', 'HOME': str(repo.path.parent),
                                   'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1', 'GIT_ATTR_NOSYSTEM': '1',
                                   'FIXTURE_GIT': base.GIT_EXECUTABLE},
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=10)

    def capture(self):
        # Selection is supplied by the fixture owner. The remembered read grant
        # is rechecked, never refreshed and never taken as permission to commit.
        with grants.registry(self.store) as db, ExitStack() as stack:
            path = self.source.path
            root = grants.trusted_directory(stack, path)
            common = grants.reg.open_at(stack, '.git', grants.reg.DIRECTORY, root)
            grants.check_common(common)
            if grants.read_grant(db, grants.key(path)) != grants.document(path, common, root):
                raise grants.Refused('enrolled primary changed')
        return selected.pin(self.fixture, 'primary')

    def proposal(self, repo, parent, tree, message):
        fields = selected.run_git(repo, 'diff-tree', '-r', '--no-renames', '--name-status', '-z',
                                  parent, tree, '--').decode().split('\0')
        self.assertEqual(fields.pop(), '')
        self.assertEqual(len(fields) % 2, 0)
        branch = base.fixture_git(repo, 'symbolic-ref', 'HEAD').strip()
        return host_review.Proposal(str(self.source.path), branch, parent, tree, message,
                                    tuple(zip(fields[::2], fields[1::2])))

    def staged(self, repo):
        return self.proposal(repo, base.fixture_git(repo, 'rev-parse', 'HEAD').strip(),
                             base.fixture_git(repo, 'write-tree').strip(), MESSAGE)

    def attempt(self, review):
        if self.capture() != self.anchor:
            return 'review stale'
        if not self.same_policy():
            return 'policy differs'
        displayed = self.staged(self.control)
        self.assertEqual((displayed.branch, displayed.parent), (self.anchor.branch, self.anchor.parent))
        if review(displayed) != 'approved':
            return 'not approved'
        if self.capture() != self.anchor or self.staged(self.private) != displayed:
            return 'review stale'
        if not self.same_policy():
            return 'policy differs'
        # The fixed policy can read unstaged files. This is a settled-fixture
        # comparison, not a way to freeze a live filesystem or arbitrary inputs.
        if base.working_files(self.source) != base.working_files(self.private):
            return 'working input differs'
        result = self.private_commit()
        tip = base.fixture_git(self.private, 'rev-parse', 'HEAD').strip()
        if result.returncode:
            self.assertEqual(tip, displayed.parent, 'Private commit outcome uncertain; not a clean refusal')
            return 'private Git refused'
        raw = selected.run_git(self.private, 'cat-file', 'commit', tip)
        headers, message = raw.split(b'\n\n', 1)
        parents = [h[7:].decode() for h in headers.splitlines() if h.startswith(b'parent ')]
        trees = [h[5:].decode() for h in headers.splitlines() if h.startswith(b'tree ')]
        if parents != [displayed.parent] or len(trees) != 1:
            return 'private result differs'
        actual = self.proposal(self.private, parents[0], trees[0], message.decode())
        if actual != displayed or self.capture() != self.anchor:
            return 'private result differs'
        if not self.same_policy():
            return 'policy differs'
        if base.fixture_git(self.private, 'write-tree').strip() != displayed.tree:
            return 'private index differs after commit'
        return 'private match only'

    def assert_sources_preserved(self):
        self.assertEqual([base.snapshot(repo) for repo in self.sources], self.before)

    def test_one_review_of_the_actual_primary_then_normal_hooks_in_private_only(self):
        primary_blob = base.fixture_git(self.source, 'rev-parse', ':plain.txt')
        for other in self.sources[1:]:
            self.assertNotEqual(base.fixture_git(other, 'rev-parse', ':plain.txt'), primary_blob)
        expected = host_review.Proposal(str(self.source.path), 'refs/heads/main', self.before[0]['head'],
                                        self.tree, MESSAGE, (('M', 'plain.txt'),))

        def approve(proposal):
            self.assertEqual(proposal, expected)
            self.assertFalse(self.log.exists())
            self.assertFalse(list(self.source.common_dir.rglob('*.lock')))
            return 'approved'

        review = Mock(side_effect=approve)
        self.assertEqual(self.attempt(review), 'private match only')
        review.assert_called_once_with(expected)
        self.assertEqual(self.log.read_text().splitlines(), list(HOOKS))
        self.assertNotEqual(base.fixture_git(self.private, 'rev-parse', 'HEAD').strip(), expected.parent)
        self.assertEqual(base.fixture_git(self.private, 'diff', '--binary'), self.before[0]['diff'])
        self.assert_sources_preserved()

    def test_nonaffirmative_review_runs_no_hooks_or_private_commit(self):
        before = base.snapshot(self.private)
        for outcome in ('declined', 'closed', 'timeout', None, True):
            with self.subTest(outcome=outcome):
                review = Mock(return_value=outcome)
                self.assertEqual(self.attempt(review), 'not approved')
                review.assert_called_once()
                self.assertFalse(self.log.exists())
                self.assertEqual(base.snapshot(self.private), before)
        self.assert_sources_preserved()

    def veto(self, name):
        self.install_hooks({name: 'echo "fixture veto" >&2\nexit 1\n'})
        before = base.snapshot(self.private)
        review = Mock(return_value='approved')
        self.assertEqual(self.attempt(review), 'private Git refused')
        review.assert_called_once()
        self.assertEqual(self.log.read_text().splitlines(), list(HOOKS[:HOOKS.index(name) + 1]))
        base.unchanged(before, base.snapshot(self.private), ('branch', 'head', 'refs', 'staged', 'cached_diff', 'diff'))
        self.assert_sources_preserved()

    def test_pre_commit_can_veto(self):
        self.veto('pre-commit')

    def test_commit_msg_can_veto(self):
        self.veto('commit-msg')

    def rewritten(self, hook, action, field):
        self.install_hooks({hook: action, 'post-commit': '"$FIXTURE_GIT" rev-parse HEAD > .git/notified-tip\n'})
        review = Mock(return_value='approved')
        self.assertEqual(self.attempt(review), 'private result differs')
        review.assert_called_once()
        shown, = review.call_args.args
        raw = selected.run_git(self.private, 'cat-file', 'commit', 'HEAD')
        headers, message = raw.split(b'\n\n', 1)
        tree = next(line[5:].decode() for line in headers.splitlines() if line.startswith(b'tree '))
        self.assertEqual(tree == shown.tree, field != 'tree')
        self.assertEqual(message == shown.message.encode(), field != 'message')
        files = base.fixture_git(self.private, 'diff', '--name-status', shown.parent, 'HEAD', '--')
        self.assertEqual(files, 'M\tplain.txt\n', 'File list alone cannot detect this change')
        self.assertEqual(self.log.read_text().splitlines(), list(HOOKS))
        self.assertEqual((self.private.git_dir / 'notified-tip').read_text(), base.fixture_git(self.private, 'rev-parse', 'HEAD'))
        self.assert_sources_preserved()

    def test_message_hook_rewrite_is_not_the_reviewed_commit(self):
        self.rewritten('commit-msg', 'printf "\\nChanged by fixture policy.\\n" >> "$1"\n', 'message')

    def test_pre_commit_restages_same_filename_but_different_hunk(self):
        self.rewritten('pre-commit', '"$FIXTURE_GIT" add -- plain.txt\n', 'tree')

    def test_revocation_during_review_stops_before_hooks(self):
        def revoke(_):
            grants.forget(self.store, self.source.path)
            return 'approved'

        review = Mock(side_effect=revoke)
        with self.assertRaisesRegex(grants.Refused, 'not approved'):
            self.attempt(review)
        review.assert_called_once()
        self.assertFalse(self.log.exists())
        self.assert_sources_preserved()

    def test_private_same_tip_branch_change_during_review_stops_before_hooks(self):
        def switch(_):
            base.fixture_git(self.private, 'switch', '-qc', 'same-tip')
            return 'approved'

        review = Mock(side_effect=switch)
        self.assertEqual(self.attempt(review), 'review stale')
        review.assert_called_once()
        self.assertEqual(base.fixture_git(self.private, 'rev-parse', 'HEAD').strip(), self.before[0]['head'])
        self.assertFalse(self.log.exists())
        self.assert_sources_preserved()

    def test_post_commit_can_change_the_index_even_when_the_commit_matches(self):
        self.install_hooks({'post-commit': '"$FIXTURE_GIT" add -- unrelated.txt\nexit 1\n'})
        review = Mock(return_value='approved')
        self.assertEqual(self.attempt(review), 'private index differs after commit')
        review.assert_called_once()
        shown, = review.call_args.args
        self.assertEqual(base.fixture_git(self.private, 'rev-parse', 'HEAD^{tree}').strip(), shown.tree)
        self.assertEqual(base.fixture_git(self.private, 'diff', '--cached', '--name-only'), 'unrelated.txt\n')
        self.assertEqual(self.log.read_text().splitlines(), list(HOOKS))
        self.assert_sources_preserved()

    def test_changed_source_index_is_not_restored_or_used_after_review(self):
        changed = []

        def operator_stage(_):
            base.fixture_git(self.source, 'add', '--', 'unrelated.txt')
            changed.append(base.snapshot(self.source))
            return 'approved'

        review = Mock(side_effect=operator_stage)
        self.assertEqual(self.attempt(review), 'review stale')
        review.assert_called_once()
        self.assertFalse(self.log.exists())
        self.assertNotEqual(changed[0]['staged'], self.before[0]['staged'])
        self.assertEqual(base.snapshot(self.source), changed[0])

    def test_change_to_enrolled_hook_during_review_stops_before_private_git(self):
        hook = self.source.git_dir / 'hooks' / 'pre-commit'
        changed = []

        def change_policy(_):
            hook.parent.mkdir(exist_ok=True)
            hook.write_text('#!/bin/sh\nexit 1\n')
            hook.chmod(0o700)
            changed.append(base.snapshot(self.source))
            return 'approved'

        review = Mock(side_effect=change_policy)
        self.assertEqual(self.attempt(review), 'policy differs')
        review.assert_called_once()
        self.assertFalse(self.log.exists())
        self.assertEqual(base.snapshot(self.source), changed[0])

    REJECT_WORKING_FILE = 'if grep -qx "reject this file" unrelated.txt; then exit 1; fi\n'

    def test_unstaged_edit_during_review_would_be_missing_from_private_hook_inputs(self):
        self.install_hooks({'pre-commit': self.REJECT_WORKING_FILE})

        def edit_only(_):
            (self.source.path / 'unrelated.txt').write_text('reject this file\n')
            return 'approved'

        review = Mock(side_effect=edit_only)
        self.assertEqual(self.attempt(review), 'working input differs')
        review.assert_called_once()
        self.assertFalse(self.log.exists())
        self.assertEqual((self.private.path / 'unrelated.txt').read_text(), 'unrelated unstaged edit\n')
        self.assertEqual((self.source.path / 'unrelated.txt').read_text(), 'reject this file\n')
        self.assertEqual(self.capture(), self.anchor, 'An index/HEAD recheck alone would miss this')

    def test_working_file_hook_vetoes_when_the_rejecting_contents_reach_the_private_copy(self):
        for repo in (self.source, self.private):
            (repo.path / 'unrelated.txt').write_text('reject this file\n')
        self.install_hooks({'pre-commit': self.REJECT_WORKING_FILE})
        review = Mock(return_value='approved')
        self.assertEqual(self.attempt(review), 'private Git refused')
        review.assert_called_once()
        self.assertEqual(self.log.read_text().splitlines(), ['pre-commit'])
        self.assert_sources_preserved()


if __name__ == '__main__':
    unittest.main()
