import copy
import json
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import Mock

import shared_git_mac as mac


class SharedGitMacTests(unittest.TestCase):
    def test_primary_must_reach_pi_session_start(self):
        with tempfile.TemporaryDirectory() as d:
            repo = SimpleNamespace(path=Path(d))
            with self.assertRaises(RuntimeError): mac.wait_primary(repo, timeout=0)
            (repo.path/'.fixture-primary-ready').write_text('Pi session ready\n')
            mac.wait_primary(repo, timeout=0)

    def test_inventory_requires_both_views_and_no_other_mounts(self):
        expected = [('/a', '/a', False), ('/bundle', '/probe', True)]
        h = {'Mounts': [dict(Source=s, Target=t, Type='bind', ReadOnly=r) for s, t, r in expected],
             'Tmpfs': {'/tmp': mac.SCRATCH}}
        mounts = [dict(Source='/host_mnt'+s, Destination=t, Type='bind', RW=not r,
                       Propagation='rprivate') for s, t, r in expected]
        mac.verify_mounts(h, mounts, expected)
        for mutate in [lambda h,m: h.update(Binds=['/x:/x']), lambda h,m: h['Tmpfs'].update({'/x':'rw'}),
                       lambda h,m: h['Mounts'][1].update(ReadOnly=False), lambda h,m: m[1].update(Source='/else'),
                       lambda h,m: m[1].update(RW=True), lambda h,m: m.append(m[0]),
                       lambda h,m: h['Mounts'][0].update(BindOptions={'Propagation':'shared'})]:
            with self.subTest(mutate=mutate):
                host, resolved = copy.deepcopy((h, mounts))
                mutate(host, resolved)
                with self.assertRaises(RuntimeError):
                    mac.verify_mounts(host, resolved, expected)

    def test_original_daemon_required_on_both_sides(self):
        for responses, calls in [([b'other\n'], 1), ([b'id\n', b'data', b'other\n'], 3)]:
            query = Mock(side_effect=responses)
            with self.assertRaises(RuntimeError):
                mac.checked(query, b'id\n', 'inspect', 'target')
            self.assertEqual(query.call_count, calls)

    def test_receipt_must_be_full_id_and_agree(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / 'cid'
            for receipt, output in [(b'a'*12, b'a'*12+b'\n'), (b'a'*64, b'b'*64+b'\n')]:
                path.write_bytes(receipt)
                with self.assertRaises(RuntimeError):
                    mac.created_id(path, output)
            self.assertEqual(mac.created_id(path, b'a'*64+b'\n'), 'a'*64)

    def test_exact_create_and_refuse_changed_inventory_before_start_or_stop(self):
        cid = 'a' * 64
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            primary, linked = root/'repos/api', root/'repos/api-a'
            common = primary/'.git'
            query = Mock()
            run = mac.Containers(query, root, Mock(), common, {'claim': 'test'}, lambda: None)
            expected = [(str(linked), str(linked), False), (str(root/'bundle'), '/probe', True),
                        (str(common), str(common), False)]
            c = dict(Labels={mac.LABEL:'test-linked'}, User=run.user, WorkingDir=str(linked), Entrypoint=[mac.PI],
                     Cmd=mac.ARGS, OpenStdin=True, Tty=True, Env=['HOME=/tmp'])
            host = dict(NetworkMode='none', ReadonlyRootfs=True, AutoRemove=False, RestartPolicy={'Name':'no'},
                        Privileged=False, CapDrop=['ALL'], SecurityOpt=['no-new-privileges'], Tmpfs={'/tmp':mac.SCRATCH},
                        Mounts=[dict(Type='bind', Source=s, Target=t, ReadOnly=r) for s,t,r in expected])
            obj = dict(Id=cid, Image=mac.IMAGE, Config=c, HostConfig=host, RestartCount=0,
                       State=dict(Status='created', ExitCode=0, StartedAt='zero', OOMKilled=False, Error=''),
                       Mounts=[dict(Type='bind', Source=s, Destination=t, RW=not r, Propagation='rprivate') for s,t,r in expected])

            def reply(*args):
                if args[0] == 'create':
                    Path(args[args.index('--cidfile')+1]).write_text(cid)
                    return (cid+'\n').encode()
                self.assertEqual(args, ('container', 'inspect', cid))
                return json.dumps([obj]).encode()

            query.side_effect = reply
            self.assertEqual(run.create('linked', SimpleNamespace(path=linked)), cid)
            argv = query.call_args_list[0].args
            self.assertIn('--pull=never', argv)
            self.assertEqual(list(argv[argv.index(mac.IMAGE)+1:]), mac.ARGS)
            self.assertEqual([argv[i+1] for i,k in enumerate(argv) if k == '--mount'],
                             [f'type=bind,src={s},dst={t}'+(',readonly' if r else '') for s,t,r in expected])
            obj['Mounts'][1]['RW'] = True
            with self.assertRaises(RuntimeError):
                run.start(cid, 'created', True)
            obj['State']['Status'] = 'running'
            with self.assertRaises(RuntimeError):
                run.stop(cid)

    def test_sessions_reuse_linked_with_original_baseline_then_stop_primary(self):
        run = Mock()
        run.inspect.return_value = {'StartedAt': 'start'}
        run.create.side_effect = ['p', 'l']
        fixture = Mock()
        fixture.state.side_effect = [dict(receipt=r) for r in (None, 'cancel', 'commit')]
        report = {}
        from unittest.mock import patch
        with patch.object(mac, 'wait_primary') as ready:
            mac.sessions(run, fixture, 'primary', 'linked', report, lambda: None)
            ready.assert_called_once_with('primary')
        self.assertEqual([c.args for c in run.start.call_args_list], [('p', 'created', False), ('l', 'created', True), ('l', 'exited', True)])
        self.assertEqual(run.stop.call_args.args, ('p',))
        self.assertEqual([c.args for c in run.remove.call_args_list], [('l',), ('p',)])
        self.assertEqual(fixture.check_approve.call_args.args, ({'receipt': None}, {'receipt': 'commit'}))

    def test_uncertain_attachment_not_retried_or_cleaned(self):
        run = Mock()
        run.inspect.return_value = {'StartedAt': 'start'}
        run.create.side_effect = ['p', 'l']
        run.start.side_effect = [None, RuntimeError('attach lost')]
        fixture = Mock()
        fixture.state.return_value = {'receipt': None}
        from unittest.mock import patch
        with patch.object(mac, 'wait_primary'), self.assertRaisesRegex(RuntimeError, 'attach lost'):
            mac.sessions(run, fixture, 'primary', 'linked', {}, lambda: None)
        self.assertEqual(run.start.call_count, 2)
        run.stop.assert_not_called()
        run.remove.assert_not_called()


if __name__ == '__main__':
    unittest.main()
