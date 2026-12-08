"""WT-04: process-loss controls for a deferred post-commit hook, not a publisher.

Each trial gets a fresh journal for ONE known fixture attempt. Only the test
observer reads the receiver's log. Recovery must work without that privilege.
"""
from contextlib import closing
from hashlib import sha256
import multiprocessing
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest

import host_baseline as base
import selected_staging as selected


# The receiver deliberately appends instead of deduplicating. SIGKILL on either
# side of the append gives Git the same failed child, with different effects.
HOOK = b'''#!/bin/sh
exec "$FIXTURE_PYTHON" -IB - <<'PY'
import os, signal, subprocess
from pathlib import Path
tip = subprocess.check_output([os.environ['FIXTURE_GIT'], 'rev-parse', 'HEAD'])
def interrupt():
    os.write(2, b'fixture hook at cut\\n')
    os.kill(os.getpid(), signal.SIGKILL)

if os.environ['CUT'] == 'before-effect':
    interrupt()
with Path(os.environ['RECEIVER']).open('ab') as out:
    out.write(tip)
    out.flush()
    os.fsync(out.fileno())
if os.environ['CUT'] == 'after-effect':
    interrupt()
PY
'''


def observed(repo):
    return (str(repo.path), base.fixture_git(repo, 'symbolic-ref', 'HEAD').strip(),
            base.fixture_git(repo, 'rev-parse', 'HEAD').strip(),
            sha256(base.regular_file(repo.git_dir / 'index').read_bytes()).hexdigest())


def hook_manifest(repo):
    # Inspect the fixture's local config, not the command-local hooksPath used
    # by baseline Git inspection. Don't follow includes to discover more hooks.
    keys = base.fixture_git(repo, 'config', '--local', '--no-includes', '--null', '--name-only', '--list').split('\0')
    base.require(not any(k == 'core.hookspath' or k.startswith(('include.', 'includeif.', 'hook.')) for k in keys),
                 'Unqualified fixture hook policy configuration')
    return {path: stamp for path, stamp in base.metadata(repo).items() if path.startswith('hooks/')}


def run_fixed_hook(private, trial, cut):
    base.require(private.path.parent == trial.parent and private.path.name.startswith('selected-stage-')
                 and private.git_dir == private.common_dir == private.path / '.git', 'Expected private fixture')
    hook = base.regular_file(private.git_dir / 'hooks/post-commit')
    base.require(hook.read_bytes() == HOOK, 'Expected only the fixed notification hook')
    return subprocess.run([base.GIT_EXECUTABLE, '-c', f'core.hooksPath={hook.parent}', 'hook', 'run', 'post-commit'],
                          cwd=private.path,
                          env={'PATH': '/usr/bin:/bin', 'LC_ALL': 'C', 'HOME': str(private.path), 'GIT_CONFIG_NOSYSTEM': '1',
                               'GIT_CONFIG_GLOBAL': '/dev/null', 'FIXTURE_GIT': base.GIT_EXECUTABLE,
                               'FIXTURE_PYTHON': sys.executable, 'CUT': cut, 'RECEIVER': str(trial / 'receiver')},
                          stdin=subprocess.DEVNULL, capture_output=True, timeout=5)


def notify(source, expected, private, policies, trial, settlement, cut):
    with closing(sqlite3.connect(trial / 'journal')) as db:
        with db:
            # This journal already belongs to one attempt. A later Git change
            # cannot turn a historical receipt into a new dispatch.
            db.execute('BEGIN IMMEDIATE')
            previous = db.execute('SELECT phase FROM attempt WHERE id=1').fetchone()
            if previous is not None:
                return 'hook returned' if previous == ('returned',) else 'hook outcome unknown'
            if settlement != 'confirmed' or observed(source) != expected or observed(private)[1:3] != expected[1:3]:
                return 'withheld'
            staged = ('ls-files', '-v', '--stage', '-z')
            if base.fixture_git(private, *staged) != base.fixture_git(source, *staged):
                return 'withheld'
            if (hook_manifest(source), hook_manifest(private)) != policies:
                return 'hook policy differs'
            if 'hooks/post-commit' not in policies[1]:
                return 'no hook configured'
            db.execute("INSERT INTO attempt VALUES (1, 'started')")
        if cut == 'before-launch':
            os._exit(73)
        result = run_fixed_hook(private, trial, cut)
        if cut in ('before-effect', 'after-effect'):
            base.require(result.returncode != 0 and b'fixture hook at cut\n' in result.stderr,
                         'Hook did not reach the interruption point')
            os._exit(73)  # Git has reaped the hook; discard the worker's reply.
        if result.returncode:
            return 'hook outcome unknown'
        if cut == 'before-receipt':
            os._exit(73)
        with db:
            db.execute("UPDATE attempt SET phase='returned' WHERE id=1")
        if cut == 'after-receipt':
            os._exit(73)
        return 'hook returned'


def worker(source, expected, private, policies, trial, settlement, cut, reply):
    with reply:
        reply.send(notify(source, expected, private, policies, trial, settlement, cut))


class DeliveryFixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='pithos-post-delivery-')
        self.addCleanup(temp.cleanup)
        fixture = base.prepare(Path(temp.name))
        self.root, self.source = fixture.root, fixture.primary
        # Pre-seed a known child commit as an already-settled control. The
        # delivery experiment has no operation to advance a source branch/index.
        parent = base.fixture_git(self.source, 'rev-parse', 'HEAD').strip()
        tree = base.stage_partial(self.source, 'plain.txt')
        base.fixture_git(self.source, 'commit', '-qm', 'test: seed settled fixture')
        self.assertEqual(base.fixture_git(self.source, 'rev-parse', 'HEAD^', 'HEAD^{tree}').splitlines(), [parent, tree])
        self.assertEqual(base.fixture_git(self.source, 'diff', '--cached', '--name-status'), '')
        self.assertIn('plain.txt', base.fixture_git(self.source, 'diff', '--name-only').splitlines())
        private = selected.materialize(fixture, selected.pin(fixture, 'primary')).git_dir.parent
        for name in base.working_files(self.source):
            shutil.copyfile(base.regular_file(self.source.path / name), private / name)
        self.private = base.checkout(private)
        hook = private / '.git/hooks/post-commit'
        hook.parent.mkdir(exist_ok=True)
        hook.write_bytes(HOOK)
        hook.chmod(0o700)
        self.policies = hook_manifest(self.source), hook_manifest(self.private)
        self.before = base.snapshot(self.source)
        self.expected = observed(self.source)
        self.tip = self.expected[2]

    def trial(self, name):
        trial = self.root / name
        trial.mkdir()
        with closing(sqlite3.connect(trial / 'journal')) as db:
            db.execute('CREATE TABLE attempt (id INTEGER PRIMARY KEY CHECK(id=1), phase TEXT NOT NULL)')
        (trial / 'receiver').touch()
        return trial

    def call(self, trial, *, settlement='confirmed', cut='none'):
        # A fresh process for every call, including after a lost reply. The
        # caller never infers completion from a missing response or a Git tip.
        ctx = multiprocessing.get_context('spawn')
        reader, writer = ctx.Pipe(duplex=False)
        with reader, writer:
            args = (self.source, self.expected, self.private, self.policies, trial, settlement, cut, writer)
            proc = ctx.Process(target=worker, args=args)
            proc.start()
            writer.close()
            try:
                proc.join(12)
                self.assertFalse(proc.is_alive(), 'fixture worker did not return')
                if proc.exitcode == 73:
                    with self.assertRaises(EOFError):
                        reader.recv()
                    return 'no reply'
                self.assertEqual(proc.exitcode, 0)
                return reader.recv()
            finally:
                if proc.is_alive():
                    proc.kill()
                    proc.join(5)
                proc.close()

    def phase(self, trial):
        with closing(sqlite3.connect(trial / 'journal')) as db:
            return db.execute('SELECT id, phase FROM attempt').fetchall()

    def effects(self, trial):
        return (trial / 'receiver').read_text().splitlines()


class PostCommitDeliveryTests(DeliveryFixture):
    def recovery(self, trial, phase, count, status):
        def inputs():
            return observed(self.source), observed(self.private), self.phase(trial)

        before = inputs()
        self.assertEqual(before[-1], [(1, phase)])
        self.assertEqual(self.effects(trial), [self.tip] * count)
        self.assertEqual(self.call(trial), status)
        self.assertEqual(inputs(), before)
        self.assertEqual(self.effects(trial), [self.tip] * count)
        return before  # Receiver contents are observer-only, not recovery inputs.

    def test_confirmed_target_runs_private_hook_once_across_duplicate_requests(self):
        trial = self.trial('normal')
        self.assertEqual(self.call(trial), 'hook returned')
        self.assertEqual(self.call(trial), 'hook returned')
        self.assertEqual(self.phase(trial), [(1, 'returned')])
        self.assertEqual(self.effects(trial), [self.tip])
        self.assertEqual(base.snapshot(self.source), self.before)

    def withheld(self, trial, settlement='confirmed'):
        self.assertEqual(self.call(trial, settlement=settlement), 'withheld')
        self.assertEqual(self.phase(trial), [])
        self.assertEqual(self.effects(trial), [])

    def test_matching_git_state_is_not_a_confirmed_publication(self):
        trial = self.trial('no-confirmation')
        for settlement in ('refused', 'unknown', None):
            with self.subTest(settlement=settlement):
                self.withheld(trial, settlement)
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_exact_ref_with_unsettled_index_does_not_notify_or_repair(self):
        base.fixture_git(self.source, 'add', '--', 'plain.txt')
        changed = base.snapshot(self.source)
        self.assertEqual(observed(self.source)[:3], self.expected[:3])
        self.assertNotEqual(changed['staged'], self.before['staged'])
        self.withheld(self.trial('index-only-mismatch'))
        self.assertEqual(base.snapshot(self.source), changed)

    def test_agreeing_host_and_private_indexes_cannot_replace_the_settled_index(self):
        staged = ('ls-files', '-v', '--stage', '-z')
        for repo in (self.source, self.private):
            base.fixture_git(repo, 'add', '--', 'plain.txt')
        self.assertEqual(base.fixture_git(self.source, *staged), base.fixture_git(self.private, *staged))
        changed = observed(self.source)
        self.assertEqual(changed[:3], self.expected[:3])
        self.assertNotEqual(changed[3], self.expected[3])
        self.withheld(self.trial('both-indexes-wrong'))
        self.assertEqual(observed(self.source), changed)

    def test_expected_index_with_old_tip_does_not_notify_or_repair(self):
        base.fixture_git(self.source, 'reset', '--soft', 'HEAD^')  # Synthetic old-ref / new-index state.
        changed = observed(self.source)
        self.assertEqual(changed[3], self.expected[3])
        self.assertNotEqual(changed[2], self.tip)
        self.withheld(self.trial('tip-only-mismatch'))
        self.assertEqual(observed(self.source), changed)

    def test_same_tip_on_other_named_branch_is_not_settlement(self):
        base.fixture_git(self.source, 'branch', 'other')
        base.fixture_git(self.source, 'symbolic-ref', 'HEAD', 'refs/heads/other')
        changed = observed(self.source)
        self.assertEqual(changed[2:], self.expected[2:])
        self.assertNotEqual(changed[1], self.expected[1])
        self.withheld(self.trial('branch-mismatch'))
        self.assertEqual(observed(self.source), changed)

    def test_hook_does_not_observe_a_private_checkout_at_another_tip(self):
        base.fixture_git(self.private, 'reset', '--soft', 'HEAD^')
        self.withheld(self.trial('private-mismatch'))
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_interruption_either_side_of_receiver_append_is_indistinguishable_on_restart(self):
        observations = []
        for count, cut in enumerate(('before-effect', 'after-effect')):
            trial = self.trial(f'history-{count}')
            self.assertEqual(self.call(trial, cut=cut), 'no reply')
            observations.append(self.recovery(trial, 'started', count, 'hook outcome unknown'))
            # Counterfactual ONLY: force the same external action once more so
            # we can measure the cost of blindly retrying in each history.
            replay = run_fixed_hook(self.private, trial, 'none')
            self.assertEqual(replay.returncode, 0, replay.stderr)
            self.assertEqual(self.effects(trial), [self.tip] * (count + 1))
        self.assertEqual(observations[0], observations[1])
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_worker_lost_after_claim_but_before_hook_launch_is_not_replayed(self):
        trial = self.trial('before-launch')
        self.assertEqual(self.call(trial, cut='before-launch'), 'no reply')
        self.recovery(trial, 'started', 0, 'hook outcome unknown')
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_hook_does_not_observe_private_staging_from_after_settlement(self):
        base.fixture_git(self.private, 'add', '--', 'plain.txt')
        self.assertEqual(observed(self.private)[1:3], self.expected[1:3])
        self.withheld(self.trial('private-index-mismatch'))
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_worker_lost_after_hook_returns_but_before_receipt_is_still_unknown(self):
        trial = self.trial('before-receipt')
        self.assertEqual(self.call(trial, cut='before-receipt'), 'no reply')
        self.recovery(trial, 'started', 1, 'hook outcome unknown')
        self.assertEqual(base.snapshot(self.source), self.before)

    def test_worker_lost_after_receipt_does_not_repeat_hook_even_if_target_moves_on(self):
        trial = self.trial('after-receipt')
        self.assertEqual(self.call(trial, cut='after-receipt'), 'no reply')
        self.assertEqual(self.phase(trial), [(1, 'returned')])
        self.assertEqual(self.effects(trial), [self.tip])
        self.assertEqual(observed(self.source), self.expected)
        base.fixture_git(self.source, 'add', '--', 'plain.txt')
        later = base.snapshot(self.source)
        self.assertNotEqual(later['staged'], self.before['staged'])
        self.recovery(trial, 'returned', 1, 'hook returned')
        self.assertEqual(base.snapshot(self.source), later)


if __name__ == '__main__':
    unittest.main()
