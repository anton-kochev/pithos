"""Offline controls. No Apple extension, Docker daemon or mounted filesystem."""
import json
from pathlib import Path
from unittest.mock import Mock, patch
import subprocess
import sys
import tempfile
import unittest

import fskit_transport as probe


class TransportTests(unittest.TestCase):
    def test_both_writers_observed_after_every_operation_even_for_atomic_replace(self):
        def local_peer(*args):
            return subprocess.check_output([sys.executable, '-IB', str(probe.PEER), *args],
                                           cwd=root, text=True).strip()

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            events = []
            probe.exchange(root, local_peer, 'a' * 24, events)
            self.assertEqual([(e['writer'], e['operation']) for e in events],
                             [(writer, op) for writer in ('guest', 'host')
                              for op in ('create', 'rename', 'replace', 'delete')])
            for i, writer in ((0, 'guest'), (4, 'host')):
                stem = 'pithos-' + writer + '-' + 'a' * 24
                self.assertEqual([e['seen'] for e in events[i:i + 4]], [
                    {stem: 'first\n', stem + '.new': None, stem + '.tmp': None},
                    {stem: None, stem + '.new': 'first\n', stem + '.tmp': None},
                    {stem: None, stem + '.new': 'replacement\n', stem + '.tmp': None},
                    {stem: None, stem + '.new': None, stem + '.tmp': None}])
            self.assertEqual(list(root.iterdir()), [])

    def test_nonshared_directory_stops_before_next_operation(self):
        with tempfile.TemporaryDirectory() as home, tempfile.TemporaryDirectory() as guest:
            def peer(*args):
                return subprocess.check_output([sys.executable, '-IB', str(probe.PEER), *args],
                                               cwd=guest, text=True).strip()
            events = []
            with self.assertRaisesRegex(RuntimeError, 'guest create'):
                probe.exchange(Path(home), peer, 'b' * 24, events)
            self.assertEqual(len(events), 1)
            self.assertTrue(all(v is None for v in events[0]['seen'].values()))
            self.assertEqual([p.name for p in Path(guest).iterdir()], ['pithos-guest-' + 'b' * 24])


class ContainerTests(unittest.TestCase):
    cid = 'a' * 64
    image = 'sha256:' + 'b' * 64
    view = Path('/Users/test/pithos-fskit-example/view')

    def scenario(self, changed=lambda c: None, *, lost_create=False, retained=False):
        calls, report = [], {}
        def query(*args):
            calls.append(args)
            if args[0] == 'create':
                if lost_create:
                    raise RuntimeError('lost create result')
                return self.cid
            if args[0] == 'inspect':
                inspect = {'Name': '/' + report['name'], 'Id': self.cid, 'Image': self.image,
                           'State': {'Status': 'created'}, 'Config': {'User': '501:20', 'WorkingDir': '/scratch',
                           'Entrypoint': ['/bin/sleep'], 'Cmd': ['600']}, 'HostConfig': {
                           'NetworkMode': 'none', 'ReadonlyRootfs': True, 'Privileged': False, 'CapDrop': ['ALL'],
                           'SecurityOpt': ['no-new-privileges'], 'Mounts': [{'Type': 'bind', 'Source': str(self.view),
                           'Target': '/scratch'}]}, 'Mounts': [{'Type': 'bind', 'Source': '/host_mnt' + str(self.view),
                           'Destination': '/scratch', 'Propagation': 'rprivate', 'RW': True}]}
                changed(inspect)
                return json.dumps([inspect])
            if args[0] in ('start', 'rm'):
                self.assertEqual(args[-1], self.cid)
                return self.cid
            if args[0] == 'ps':
                return self.cid if retained else ''
            self.fail(args)
        def run():
            probe.use_container(query, self.view, self.image, '501:20', report, lambda: None,
                                lambda cid: calls.append(('exchange', cid)))
        return run, report, calls

    def test_only_one_rw_view_and_no_additional_authority(self):
        run, report, calls = self.scenario()
        run()
        self.assertEqual([x[0] for x in calls], ['create', 'inspect', 'start', 'exchange', 'rm', 'ps'])
        self.assertEqual(report['container_state'], 'removed')
        create = calls[0]
        self.assertEqual([create[i+1] for i, a in enumerate(create) if a == '--mount'],
                         [f'type=bind,src={self.view},dst=/scratch'])
        for flag in ('--pull=never', '--network=none', '--cap-drop=ALL', '--read-only', '--no-healthcheck',
                     '--security-opt=no-new-privileges', '--user=501:20'):
            self.assertIn(flag, create)

    def test_unexpected_bind_or_privilege_never_starts_peer(self):
        for change in (lambda c: c['Mounts'][0].update(Source=str(self.view.parent / 'backing')),
                       lambda c: c['HostConfig']['Mounts'][0].update(Source=str(self.view.parent / 'backing')),
                       lambda c: c['Mounts'][0].update(RW=False),
                       lambda c: c['Mounts'].append({'Type': 'volume'}),
                       lambda c: c['HostConfig'].update(Binds=['/extra:/extra']),
                       lambda c: c['HostConfig'].update(Privileged=True)):
            run, report, calls = self.scenario(change)
            with self.assertRaises(RuntimeError):
                run()
            self.assertNotIn('start', [x[0] for x in calls])
            self.assertEqual(report['container_state'], 'removed')

    def test_ambiguous_create_or_ownership_does_not_remove_by_guess(self):
        for opts in ({'lost_create': True}, {'changed': lambda c: c.update(Name='/other')}):
            run, report, calls = self.scenario(**opts)
            with self.assertRaises(RuntimeError):
                run()
            self.assertNotIn('rm', [x[0] for x in calls])
            self.assertNotEqual(report['container_state'], 'removed')

    def test_removal_reply_alone_does_not_settle(self):
        run, report, calls = self.scenario(retained=True)
        with self.assertRaises(RuntimeError):
            run()
        self.assertNotEqual(report['container_state'], 'removed')
        self.assertEqual([x[0] for x in calls].count('rm'), 1)


class HostEvidenceTests(unittest.TestCase):
    def test_require_exact_guest_create_log_from_selected_extension(self):
        bundle = Path('/Users/test/Example.app/Contents/Extensions/Example.appex')
        sender = str(bundle / 'Contents/MacOS/Example')
        tag = 'pithos-guest-' + 'e' * 24
        event = dict(senderImagePath=sender, eventType='logEvent', subsystem=probe.SUBSYSTEM,
                     category='create', eventMessage=tag, timestamp='2026-12-07 01:02:03')
        self.assertEqual(probe.witness([event], bundle, tag), [event])
        for patch in ({'senderImagePath': '/usr/bin/python3'}, {'senderImagePath': sender + '/../../other'},
                      {'eventMessage': tag + '.tmp'}, {'eventType': 'unknown'}, {'category': 'lookup'},
                      {'subsystem': 'container'}):
            with self.assertRaises(RuntimeError):
                probe.witness([{**event, **patch}], bundle, tag)
        with self.assertRaises(RuntimeError):
            probe.witness([], bundle, tag)

    def test_malformed_log_records_are_not_a_valid_witness(self):
        bundle = Path('/Users/test/Example.appex')
        for malformed in ({'eventType': 'logEvent'}, ['not an event'], [dict(senderImagePath=None)]):
            with self.assertRaises(RuntimeError):
                probe.witness(malformed, bundle, 'pithos-guest-' + 'e' * 24)

    def test_no_unmount_after_uncertain_container_settlement_or_changed_mount(self):
        view = Path('/Users/test/pithos-fskit-fresh/view')
        row = f'fixture on {view} (lifs, local)'
        for state, current in [('create unconfirmed', row), ('removal unconfirmed', row),
                               ('removed', row.replace('fixture', 'other'))]:
            commands = []
            def host(*argv):
                commands.append(argv)
                return current
            with self.assertRaises(RuntimeError):
                probe.unmount(host, view, {'mount_record': row, 'container_state': state})
            self.assertNotIn('/sbin/umount', [a[0] for a in commands])

    def test_normal_unmount_checks_exact_row_before_and_absence_after(self):
        view = Path('/Users/test/fresh/view')
        row = f'fixture on {view} (lifs, local)'
        calls, replies = [], iter([row, '', row.replace('view', 'view-other')])
        def host(*argv):
            calls.append(argv)
            return next(replies)
        report = {'mount_record': row, 'container_state': 'removed'}
        probe.unmount(host, view, report)
        self.assertEqual(calls, [('/sbin/mount',), ('/sbin/umount', str(view)), ('/sbin/mount',)])
        self.assertEqual(report['mount_state'], 'unmounted')


class AttemptTests(unittest.TestCase):
    def test_wrong_backing_refuses_before_container_create(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            view = root / 'view'
            mounted = []
            def host(*argv):
                if argv == ('/sbin/mount',):
                    return '\n'.join(mounted)
                if argv[:3] == ('/sbin/mount', '-t', 'passthrough'):
                    mounted.append(f'source on {view} (lifs, local)')
                    # No files from the backing directory are visible at this path.
                    return ''
                if argv == ('/sbin/umount', str(view)):
                    mounted.clear()
                    return ''
                self.fail(argv)
            report = dict(container_state='not requested', events=[])
            docker = Mock(side_effect=AssertionError('requested Docker with wrong backing'))
            with self.assertRaisesRegex(RuntimeError, 'Mac view.*backing'):
                probe.attempt(root, Path('/fixture.appex'), ContainerTests.image, docker, host, report,
                              lambda: None, 'e' * 24)
            docker.assert_not_called()
            self.assertEqual(list(view.iterdir()), [])
            self.assertEqual(report['mount_state'], 'unmounted')
            self.assertEqual(report['container_state'], 'not requested')

    def test_wrong_guest_backing_refuses_before_any_guest_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            view, backing = root / 'view', root / 'backing'
            mounted, actions = [], []
            def host(*argv):
                if argv == ('/sbin/mount',):
                    return '\n'.join(mounted)
                if argv[:3] == ('/sbin/mount', '-t', 'passthrough'):
                    marker, = backing.iterdir()
                    (view / marker.name).write_bytes(marker.read_bytes())
                    mounted.append(f'source on {view} (lifs, local)')
                    return ''
                if argv == ('/sbin/umount', str(view)):
                    self.assertEqual(report['container_state'], 'removed')
                    mounted.clear()
                    return ''
                self.fail(argv)
            def container(query, path, image, user, r, save, body):
                r['container_state'] = 'owned'
                try:
                    body('fixture-id')
                finally:
                    r['container_state'] = 'removed'
            def query(*args):
                actions.append(args[-2])
                self.assertEqual(args[-2], 'identify', 'attempted guest operation before identifying backing')
                return json.dumps('wrong scratch marker contents')
            report = dict(container_state='not requested', events=[])
            with patch.object(probe, 'use_container', side_effect=container), self.assertRaisesRegex(RuntimeError, 'Guest view.*backing'):
                probe.attempt(root, Path('/fixture.appex'), ContainerTests.image, query, host, report,
                              lambda: None, 'e' * 24)
            self.assertEqual(actions, ['identify'])
            self.assertEqual(report['events'], [])
            self.assertEqual(report['mount_state'], 'unmounted')

    def test_only_mount_fresh_scratch_and_wait_for_witness_after_settlement(self):
        tag = 'pithos-guest-' + 'e' * 24
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            view, backing = root / 'view', root / 'backing'
            bundle = Path('/Users/test/Example.appex')
            row = f'source on {view} (lifs, local)'
            mounted, observations = [], []
            def host(*argv):
                if argv == ('/sbin/mount',):
                    return '\n'.join(mounted)
                if argv == ('/sbin/mount', '-t', 'passthrough', str(backing), str(view)):
                    marker, = backing.iterdir()
                    self.assertRegex(marker.name, '^pithos-source-[0-9a-f]{24}$')
                    self.assertEqual(list(view.iterdir()), [])
                    (view / marker.name).write_bytes(marker.read_bytes())  # Simulated mount, not FSKit.
                    mounted.append(row)
                    return ''
                if argv == ('/sbin/umount', str(view)):
                    self.assertEqual(report['container_state'], 'removed')
                    mounted.remove(row)
                    return ''
                if argv[0] == '/usr/bin/log':
                    self.assertFalse(mounted)
                    self.assertIn(tag, argv[-1])
                    return json.dumps([dict(eventType='logEvent', senderImagePath=str(bundle/'Contents/MacOS/ext'),
                                            subsystem=probe.SUBSYSTEM, category='create', eventMessage=tag)])
                self.fail(argv)
            def container(query, path, image, user, r, save, body):
                self.assertEqual(path, view)
                self.assertEqual(mounted, [row])
                r['container_state'] = 'owned'
                body('fake-id')
                r['container_state'] = 'removed'
            def exchange(src, guest, nonce, events):
                self.assertEqual(src, backing)
                guest('observe', tag)
                observations.append(nonce)
            report = dict(container_state='not requested', events=[])
            def query(*args):
                self.assertEqual(args[:2], ('exec', 'fake-id'))
                return probe.local_peer(view, *args[-2:])
            with patch.object(probe, 'use_container', side_effect=container), patch.object(probe, 'exchange', side_effect=exchange):
                probe.attempt(root, bundle, ContainerTests.image, query, host, report, lambda: None, 'e' * 24)
            proof = report['backing_check']
            self.assertEqual(proof['Mac view'], proof['expected'])
            self.assertEqual(proof['Guest view'], proof['expected'])
            self.assertEqual(observations, ['e' * 24])
            self.assertEqual(report['witness'][0]['eventMessage'], tag)
            self.assertEqual(report['mount_state'], 'unmounted')

    def test_uncertain_synchronized_share_inventory_stops_before_mount(self):
        for answer in ('', 'yes', 'unknown', 'inside a sync share'):
            with self.assertRaises(RuntimeError):
                probe.require_virtual_share(answer)
        self.assertEqual(probe.require_virtual_share('no synchronized share'), 'no synchronized share')

    def test_non_mac_entrypoint_does_not_create_fixture(self):
        with patch.object(probe.sys, 'platform', 'linux'), patch.object(probe.tempfile, 'mkdtemp', side_effect=AssertionError()):
            self.assertEqual(probe.main([]), 1)


if __name__ == '__main__':
    unittest.main()
