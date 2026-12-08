"""Disposable coordination model. No Docker, mounts or live registry."""
from contextlib import closing
from dataclasses import dataclass, replace
import multiprocessing
import re
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import uuid
import unittest

from mount_compatibility import identity_chain, overlaps


def reserve(db, owner, view, auxiliary=()):
    with closing(sqlite3.connect(db, isolation_level=None, timeout=3)) as conn:
        conn.execute('BEGIN IMMEDIATE')
        proposed = [(p, identity_chain(p), i == 0) for i, p in enumerate((view, *auxiliary))]
        for path, private in conn.execute('SELECT path, private FROM binds'):
            existing = identity_chain(Path(path))
            if any((private or is_view) and overlaps(existing, chain)
                   for _, chain, is_view in proposed):
                return False
        conn.executemany('INSERT INTO binds VALUES (?, ?, ?)',
                         [(owner, str(p), is_view) for p, _, is_view in proposed])
        conn.commit()
        return True


def release_reaped(db, claim, supervised):
    # Fixture-only: each fresh claim has at most one non-forking child, never restarted.
    # Only the trusted supervisor supplies this table; no PID lookup or guest report.
    child = supervised.get(claim)
    if child is None or child.poll() is None:
        return False
    with closing(sqlite3.connect(db, isolation_level=None, timeout=3)) as conn:
        conn.execute('BEGIN IMMEDIATE')
        removed = conn.execute('DELETE FROM binds WHERE owner = ?', (claim,)).rowcount
        conn.commit()
        return removed > 0


@dataclass(frozen=True)
class Consumer:
    claim: str
    daemon: str
    container: str


@dataclass(frozen=True)
class Observation:
    consumer: Consumer
    launch: str
    container: str


def observe_closed(owner, private_id, query):
    # Precondition: supervisor has closed this launch; the original endpoint and
    # claim are fixed. The adapter returns complete stdout or raises on failure.
    if (not isinstance(private_id, bytes) or not re.fullmatch(b'[0-9a-f]{64}', private_id)
            or private_id.decode('ascii') != owner.container or not owner.daemon):
        return None
    info = ('info', '--format', '{{.ID}}')
    expected = (owner.daemon + '\n').encode()
    try:
        if query(*info) != expected:
            return None
        listed = query('container', 'ls', '--all', '--no-trunc', '--filter',
                       'id=' + owner.container, '--format', '{{.ID}}')
        if query(*info) != expected or listed != b'':
            return None
    except OSError:
        return None
    return Observation(owner, 'closed', 'removed')


def release_container_model(db, owner, observation, servers):
    # The fixture supplies irreversible terminal daemon facts, not a cached listing.
    if observation != Observation(owner, 'closed', 'removed'):
        return False
    server = servers.get(owner.claim)
    if server is None or server.poll() != 0:
        return False
    return release_reaped(db, owner.claim, servers)


def contender(db, owner, view, barrier, result):
    barrier.wait(timeout=10)
    result.put((owner, reserve(db, owner, view)))


class ViewReservationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.view = self.root / 'views' / 'a'
        self.view.mkdir(parents=True)
        self.other = self.root / 'views' / 'b'
        self.other.mkdir()
        self.db = self.root / 'ledger.sqlite'
        with closing(sqlite3.connect(self.db)) as conn:
            conn.execute('CREATE TABLE binds(owner TEXT, path TEXT, private INTEGER)')

    def test_only_one_process_can_claim_same_view_and_exit_does_not_release(self):
        ctx = multiprocessing.get_context('spawn')
        barrier, result = ctx.Barrier(2), ctx.Queue()
        workers = [ctx.Process(target=contender, args=(self.db, name, self.view, barrier, result))
                   for name in ('plain', 'managed')]
        try:
            for worker in workers:
                worker.start()
            for worker in workers:
                worker.join(15)
                self.assertEqual(worker.exitcode, 0)
            replies = dict(result.get(timeout=2) for _ in workers)
            self.assertEqual(sorted(replies.values()), [False, True])
            self.assertFalse(reserve(self.db, 'after-restart', self.view))
            self.assertTrue(reserve(self.db, 'independent', self.other))
        finally:
            for worker in workers:
                if worker.is_alive():
                    worker.kill()
                    worker.join(5)
            result.close()
            result.join_thread()

    def test_release_requires_exact_reaped_consumer_not_launcher_exit(self):
        # The parent models a trusted supervisor that outlives a launch request.
        claim = uuid.uuid4().hex
        ctx = multiprocessing.get_context('spawn')
        launcher = ctx.Process(target=reserve, args=(self.db, claim, self.view, (self.other,)))
        launcher.start()
        launcher.join(10)
        self.assertEqual(launcher.exitcode, 0)
        self.assertFalse(reserve(self.db, 'pending', self.view))
        self.assertFalse(release_reaped(self.db, claim, {}))
        with subprocess.Popen([sys.executable, '-I', '-c',
                               'import sys; sys.stdin.buffer.read()'], cwd=self.view,
                              stdin=subprocess.PIPE) as child:
            try:
                supervised = {claim: child}
                self.assertIsNone(child.poll())
                self.assertFalse(release_reaped(self.db, claim, supervised))
                self.assertFalse(reserve(self.db, 'while-live', self.other))
                child.stdin.close()
                self.assertEqual(child.wait(timeout=5), 0)
                self.assertFalse(release_reaped(self.db, claim, {}))
                self.assertFalse(reserve(self.db, 'after-lost-observation', self.view))
                self.assertTrue(release_reaped(self.db, claim, supervised))
                newer = uuid.uuid4().hex
                self.assertTrue(reserve(self.db, newer, self.view, (self.other,)))
                self.assertFalse(release_reaped(self.db, claim, supervised))
                self.assertFalse(reserve(self.db, 'stale-reply', self.view))
            finally:
                child.kill()
                child.wait(timeout=5)

    def test_exited_restartable_or_uncertain_consumer_keeps_claim_after_server_exit(self):
        owner = Consumer(uuid.uuid4().hex, 'fixture-daemon', 'ab' * 32)
        self.assertTrue(reserve(self.db, owner.claim, self.view))
        with subprocess.Popen([sys.executable, '-I', '-c', 'pass']) as server:
            server.wait(timeout=5)
            servers = {owner.claim: server}
            gone = Observation(owner, 'closed', 'removed')
            for incomplete in (replace(gone, container='exited'), replace(gone, container='running'),
                               replace(gone, launch='pending'), replace(gone, launch='unknown'),
                               replace(gone, container='unknown'), None,
                               replace(gone, consumer=replace(owner, container='cd' * 32)),
                               replace(gone, consumer=replace(owner, daemon='other-daemon')),
                               replace(gone, consumer=replace(owner, claim='old-claim'))):
                with self.subTest(observation=incomplete):
                    self.assertFalse(release_container_model(self.db, owner, incomplete, servers))
                    self.assertFalse(reserve(self.db, 'blocked', self.view))
            self.assertTrue(release_container_model(self.db, owner, gone, servers))
            self.assertTrue(reserve(self.db, 'next', self.view))

    def test_closed_launch_observer_queries_original_id_not_name(self):
        owner = Consumer(uuid.uuid4().hex, 'daemon-one', 'a' * 64)
        cid = owner.container.encode()
        for listed, after, expect_absent in ((cid + b'\n', b'daemon-one\n', False),
                                             (b'', b'daemon-one\n', True),
                                             (b'', b'daemon-two\n', False),
                                             (b'b' * 64 + b'\n', b'daemon-one\n', False),
                                             (b' \n', b'daemon-one\n', False)):
            with self.subTest(listed=listed, after=after):
                calls = []
                replies = iter((b'daemon-one\n', listed, after))

                def query(*args):
                    calls.append(args)
                    return next(replies)

                got = observe_closed(owner, cid, query)
                self.assertEqual(got, Observation(owner, 'closed', 'removed') if expect_absent else None)
                self.assertIn(('container', 'ls', '--all', '--no-trunc', '--filter',
                               'id=' + owner.container, '--format', '{{.ID}}'), calls)
                self.assertEqual(calls[0], ('info', '--format', '{{.ID}}'))
                self.assertEqual(calls[-1], calls[0])

    def test_ambiguous_create_or_lost_reply_never_becomes_absence(self):
        owner = Consumer(uuid.uuid4().hex, 'daemon-one', 'a' * 64)
        for receipt in (None, b'', b'a' * 63, b'b' * 64, b'a' * 64 + b'\n'):
            self.assertIsNone(observe_closed(owner, receipt, lambda *_: self.fail('unexpected query')))
        for replies in ((b'foreign\n',), (b'daemon-one\n', OSError()),
                        (b'daemon-one\n', b'', OSError())):
            stream = iter(replies)

            def query(*_):
                value = next(stream)
                if isinstance(value, OSError):
                    raise value
                return value

            self.assertIsNone(observe_closed(owner, owner.container.encode(), query))

    def test_failed_drain_is_not_confirmed_settlement(self):
        owner = Consumer(uuid.uuid4().hex, 'fixture-daemon', 'de' * 32)
        self.assertTrue(reserve(self.db, owner.claim, self.view))
        gone = Observation(owner, 'closed', 'removed')
        with subprocess.Popen([sys.executable, '-I', '-c', 'raise SystemExit(1)']) as server:
            self.assertEqual(server.wait(timeout=5), 1)
            self.assertFalse(release_container_model(self.db, owner, gone, {owner.claim: server}))
            self.assertFalse(reserve(self.db, 'next', self.view))

    def test_removed_consumer_cannot_release_while_server_has_a_pending_write(self):
        owner = Consumer(uuid.uuid4().hex, 'fixture-daemon', 'ef' * 32)
        gone = Observation(owner, 'closed', 'removed')
        self.assertTrue(reserve(self.db, owner.claim, self.view))
        # One non-forking worker, no listener: EOF drains its only accepted write.
        script = ('from pathlib import Path; import sys; print("accepted", flush=True); '
                  'sys.stdin.buffer.read(); Path("receipt").write_bytes(b"old write")')
        with subprocess.Popen([sys.executable, '-I', '-c', script], cwd=self.view,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as server:
            try:
                self.assertEqual(server.stdout.readline(), b'accepted\n')
                self.assertFalse((self.view / 'receipt').exists())
                self.assertFalse(release_container_model(self.db, owner, gone, {owner.claim: server}))
                self.assertFalse(reserve(self.db, 'too-soon', self.view))
                server.stdin.close()
                self.assertEqual(server.wait(timeout=5), 0)
                self.assertEqual((self.view / 'receipt').read_bytes(), b'old write')
                self.assertFalse(release_container_model(self.db, owner, gone, {}))
                self.assertTrue(release_container_model(self.db, owner, gone, {owner.claim: server}))
                self.assertTrue(reserve(self.db, 'next', self.view))
            finally:
                server.kill()
                server.wait(timeout=5)

    def test_auxiliary_parent_conflicts_in_both_orders(self):
        external = self.root / 'external'
        external.mkdir()
        self.assertTrue(reserve(self.db, 'plain', external, (self.view.parent,)))
        self.assertFalse(reserve(self.db, 'managed', self.view))
        third = self.root / 'third'
        third.mkdir()
        self.assertFalse(reserve(self.db, 'other', third, (external,)))
        self.assertTrue(reserve(self.db, 'clean', third))


if __name__ == '__main__':
    unittest.main()
