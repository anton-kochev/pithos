"""Join private candidate preparation to the settled-target delivery fixture.

Only known test-authored policy, no user repository inputs or host publisher.
The source is pre-seeded; a matching private commit is not settlement evidence.
"""
from hashlib import sha256
import subprocess
import sys
import unittest

import host_baseline as base
import test_post_commit_delivery as delivery


EARLY = {
    'pre-commit': b'''case "$FIXTURE_POLICY" in
pre-veto) exit 1 ;;
restage) "$FIXTURE_GIT" add -- plain.txt ;;
esac
''',
    'prepare-commit-msg': b'''test "$2" = message
''',
    'commit-msg': b'''case "$FIXTURE_POLICY" in
msg-veto) exit 1 ;;
rewrite) printf 'fixture policy changed the message\\n' >> "$1" ;;
esac
''',
}
POLICY = {name: b'#!/bin/sh\nset -eu\n' + f'echo {name} >> .git/early-order\n'.encode() + body
          for name, body in EARLY.items()}
POLICY['post-commit'] = delivery.HOOK


def install(directory, name, body):
    directory.mkdir(exist_ok=True)
    path = directory / name
    path.write_bytes(body)
    path.chmod(0o700)


class DeferredPrimaryHooksTests(delivery.DeliveryFixture):
    def setUp(self):
        super().setUp()
        for repo in (self.source, self.private):
            for name, body in POLICY.items():
                install(repo.git_dir / 'hooks', name, body)
        self.pin_policy(with_post=True)
        self.run_dir = self.trial('deferred-policy')
        self.order = self.private.git_dir / 'early-order'
        self.parent, self.author_date, self.committer_date = base.fixture_git(
            self.source, 'show', '-s', '--format=%P%n%aI%n%cI', 'HEAD').splitlines()
        # Reconstruct the approved change in private without publishing to the
        # source: same parent, staged tree, fixture identity, dates and message.
        base.fixture_git(self.private, 'reset', '--soft', self.parent)
        self.assertEqual(base.fixture_git(self.private, 'diff', '--cached', '--name-status'), 'M\tplain.txt\n')

    def pin_policy(self, *, with_post):
        # The oracle is the test literals, not either repository's claims about
        # which hooks to run. This isn't discovery of arbitrary Git policy.
        self.pinned = {f'hooks/{name}': [0o700, sha256(body).hexdigest()] for name, body in POLICY.items()
                       if with_post or name != 'post-commit'}
        for repo in (self.source, self.private):
            self.assertEqual(delivery.hook_manifest(repo), self.pinned)
        self.policies = self.pinned, self.pinned
        self.before = base.snapshot(self.source)

    def candidate(self, mode='pass'):
        private = self.private
        base.require(delivery.hook_manifest(self.source) == self.pinned == delivery.hook_manifest(private),
                     'Unexpected fixture hook policy')
        self.assertEqual(private.git_dir, private.path / '.git')
        self.assertEqual(private.path.parent, self.root)
        self.assertTrue(private.path.name.startswith('selected-stage-'))
        # Only this private Git command uses the early hook directory. The
        # complete policy stays in place for the later post-commit dispatch.
        hooks = self.run_dir / 'candidate-hooks'
        hooks.mkdir(mode=0o700)
        for name in EARLY:
            install(hooks, name, POLICY[name])
        return subprocess.run([base.GIT_EXECUTABLE, '-c', f'core.hooksPath={hooks}',
                               '-c', 'user.name=Pithos fixture', '-c', 'user.email=fixture@example.invalid',
                               'commit', '--cleanup=verbatim', '-m', 'test: seed settled fixture'], cwd=private.path,
                              env={'PATH': '/usr/bin:/bin', 'LC_ALL': 'C', 'HOME': str(private.path),
                                   'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1', 'GIT_ATTR_NOSYSTEM': '1',
                                   'GIT_AUTHOR_DATE': self.author_date, 'GIT_COMMITTER_DATE': self.committer_date,
                                   'FIXTURE_GIT': base.GIT_EXECUTABLE, 'FIXTURE_POLICY': mode,
                                   'FIXTURE_PYTHON': sys.executable, 'CUT': 'none', 'RECEIVER': str(self.run_dir / 'receiver')},
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=5)

    def test_only_the_post_commit_notification_waits_for_settlement(self):
        result = self.candidate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.order.read_text().splitlines(), ['pre-commit', 'prepare-commit-msg', 'commit-msg'])
        self.assertEqual(base.fixture_git(self.private, 'rev-parse', 'HEAD').strip(), self.tip)
        self.assertEqual(self.effects(self.run_dir), [], 'post-commit already notified on the private commit')
        self.assertEqual(self.phase(self.run_dir), [])
        self.assertEqual(self.call(self.run_dir, settlement='unknown'), 'withheld')
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(self.call(self.run_dir), 'hook returned')
        self.assertEqual(self.call(self.run_dir), 'hook returned')
        self.assertEqual(self.effects(self.run_dir), [self.tip])
        self.assertEqual(self.order.read_text().splitlines(), list(EARLY), 'veto hooks ran again on delivery')
        self.assertEqual(base.snapshot(self.source), self.before)

    def not_delivered(self, mode, early_order, private_commit):
        result = self.candidate(mode)
        self.assertEqual(result.returncode == 0, private_commit, result.stderr)
        self.assertEqual(self.order.read_text().splitlines(), early_order)
        tip = base.fixture_git(self.private, 'rev-parse', 'HEAD').strip()
        self.assertNotEqual(tip, self.tip)
        self.assertEqual(tip == self.parent, not private_commit)
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(self.call(self.run_dir), 'withheld')
        self.assertEqual(self.phase(self.run_dir), [])
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_pre_commit_still_vetoes_before_message_hooks(self):
        self.not_delivered('pre-veto', ['pre-commit'], False)

    def test_commit_msg_still_vetoes(self):
        self.not_delivered('msg-veto', list(EARLY), False)

    def test_rewritten_message_never_notifies(self):
        self.not_delivered('rewrite', list(EARLY), True)
        self.assertIn('fixture policy changed the message', base.fixture_git(self.private, 'show', '-s', '--format=%B'))

    def test_new_hunk_in_same_file_never_notifies(self):
        self.not_delivered('restage', list(EARLY), True)
        self.assertEqual(base.fixture_git(self.private, 'diff', '--name-status', self.tip, 'HEAD'), 'M\tplain.txt\n')

    def test_additional_source_policy_is_not_silently_dropped(self):
        # A Git reference update may itself be subject to policy. Never replace
        # an unfamiliar policy directory with a partial list and call it normal.
        install(self.source.git_dir / 'hooks', 'reference-transaction', b'#!/bin/sh\nexit 1\n')
        changed = base.snapshot(self.source)
        with self.assertRaisesRegex(RuntimeError, 'hook policy'):
            self.candidate()
        self.assertFalse(self.order.exists())
        self.assertEqual(base.fixture_git(self.private, 'rev-parse', 'HEAD').strip(), self.parent)
        self.assertEqual(self.phase(self.run_dir), [])
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(base.snapshot(self.source), changed)

    def test_existing_custom_hooks_path_is_not_mistaken_for_the_default_layout(self):
        alternate = self.source.git_dir / 'other-policy'
        install(alternate, 'pre-commit', b'#!/bin/sh\nexit 1\n')
        base.fixture_git(self.source, 'config', '--local', 'core.hooksPath', str(alternate))
        # Observe this as existing config, not as a config change since capture.
        self.source = base.checkout(self.source.path)
        changed = base.snapshot(self.source)
        with self.assertRaisesRegex(RuntimeError, 'hook policy'):
            self.candidate()
        self.assertFalse(self.order.exists())
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(base.snapshot(self.source), changed)

    def test_local_includes_and_configured_hook_keys_are_outside_this_file_only_check(self):
        empty = self.root / 'empty-config'
        empty.touch()
        for key, value in (('include.path', str(empty)), ('hook.fixture.enabled', 'false')):
            with self.subTest(key=key):
                base.fixture_git(self.source, 'config', '--local', key, value)
                self.source = base.checkout(self.source.path)
                with self.assertRaisesRegex(RuntimeError, 'hook policy'):
                    self.candidate()
                self.assertFalse(self.order.exists())
                self.assertEqual(self.effects(self.run_dir), [])
                base.fixture_git(self.source, 'config', '--local', '--unset', key)
                self.source = base.checkout(self.source.path)

    def test_changed_private_validator_is_not_replaced_by_a_passing_copy(self):
        install(self.private.git_dir / 'hooks', 'pre-commit', b'#!/bin/sh\nexit 1\n')
        with self.assertRaisesRegex(RuntimeError, 'hook policy'):
            self.candidate()
        self.assertFalse(self.order.exists())
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_removing_post_commit_after_preparation_is_not_the_same_as_no_hook_configured(self):
        result = self.candidate()
        self.assertEqual(result.returncode, 0, result.stderr)
        (self.source.git_dir / 'hooks/post-commit').unlink()
        changed = base.snapshot(self.source)
        self.assertEqual(self.call(self.run_dir), 'hook policy differs')
        self.assertEqual(self.phase(self.run_dir), [])
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(base.snapshot(self.source), changed)

    def test_private_post_commit_mode_change_after_preparation_refuses_before_claim(self):
        result = self.candidate()
        self.assertEqual(result.returncode, 0, result.stderr)
        hook = self.private.git_dir / 'hooks/post-commit'
        hook.chmod(0o600)
        self.assertEqual(hook.read_bytes(), delivery.HOOK)
        self.assertEqual(self.call(self.run_dir), 'hook policy differs')
        self.assertEqual(self.phase(self.run_dir), [])
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_no_post_commit_configured_creates_no_hook_or_delivery_claim(self):
        for repo in (self.source, self.private):
            (repo.git_dir / 'hooks/post-commit').unlink()
        self.pin_policy(with_post=False)
        result = self.candidate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.order.read_text().splitlines(), list(EARLY))
        self.assertEqual(self.call(self.run_dir), 'no hook configured')
        self.assertEqual(self.phase(self.run_dir), [])
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertFalse((self.private.git_dir / 'hooks/post-commit').exists())
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_lost_hook_receipt_does_not_repeat_candidate_or_notification(self):
        result = self.candidate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.effects(self.run_dir), [])
        self.assertEqual(self.call(self.run_dir, cut='before-receipt'), 'no reply')
        self.assertEqual(self.effects(self.run_dir), [self.tip])
        self.assertEqual(self.phase(self.run_dir), [(1, 'started')])
        self.assertEqual(self.call(self.run_dir), 'hook outcome unknown')
        self.assertEqual(self.effects(self.run_dir), [self.tip])
        self.assertEqual(self.order.read_text().splitlines(), list(EARLY))
        self.assertEqual(delivery.observed(self.source), self.expected)
        self.assertEqual(base.snapshot(self.source), self.before)


if __name__ == '__main__':
    unittest.main()
