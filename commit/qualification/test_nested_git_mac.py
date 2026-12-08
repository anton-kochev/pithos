import json
from pathlib import Path
import tempfile
import unittest

import nested_git_mac as probe
import shared_git_mac as helpers


class DockerDouble:
    def __init__(self, root, fault=None):
        self.root = root
        self.fault = fault
        self.calls = []
        self.objects = {}
        self.ids = dict(primary='a'*64, linked='b'*64)

    def __call__(self, *args):
        self.calls.append(args)
        if args[0] == 'create':
            role, tag, common = args[-3:]
            cid = self.ids[role]
            for required in ('--pull=never', '--network=none', '--restart=no', '--read-only',
                             '--cap-drop=ALL', '--security-opt=no-new-privileges'):
                assert required in args
            assert args[-6:-3] == ('-I', '-c', probe.GUEST)
            if role == 'linked':
                assert self.objects[self.ids['primary']]['State']['Status'] == 'running'
                assert (self.root/'primary/.git/primary-marker').read_text() == 'fixture:pinned'
            assert args[args.index('--entrypoint='+probe.PYTHON)+1] == helpers.IMAGE
            workspace = args[args.index('--workdir')+1]
            mounts = [dict(field.split('=', 1) for field in args[i+1].split(','))
                      for i, key in enumerate(args) if key == '--mount']
            configured = [dict(Type=m['type'], Source=m['src'], Target=m['dst']) for m in mounts]
            resolved = [dict(Type=m['type'], Source='/host_mnt'+m['src'], Destination=m['dst'], RW=True,
                             Propagation='rprivate') for m in mounts]
            if self.fault == 'inventory':
                resolved[-1]['RW'] = False
            label = args[args.index('--label')+1].split('=', 1)[1]
            obj = dict(Id=cid, Image=helpers.IMAGE,
                       Config=dict(Labels={probe.LABEL:label}, User=next(a[7:] for a in args if a.startswith('--user=')),
                                   WorkingDir=workspace, Entrypoint=[probe.PYTHON], Cmd=list(args[-6:])),
                       HostConfig=dict(NetworkMode='none', ReadonlyRootfs=True, AutoRemove=False,
                                       RestartPolicy={'Name':'no'}, Privileged=False, CapDrop=['ALL'],
                                       SecurityOpt=['no-new-privileges'], Mounts=configured, Tmpfs={'/tmp':helpers.SCRATCH}),
                       Mounts=resolved, RestartCount=0, State=dict(Status='created', Start='zero', StartedAt='zero',
                                                                   ExitCode=0, OOMKilled=False, Error=''))
            self.objects[cid] = obj
            Path(args[args.index('--cidfile')+1]).write_text(cid)
            return (cid+'\n').encode()
        if args[:2] == ('container', 'inspect'):
            return json.dumps([self.objects[args[2]]]).encode()
        if args[0] == 'start':
            cid = args[-1]
            self.objects[cid]['State'].update(Status='running', StartedAt=cid[0])
            common = self.root/'primary/.git'
            if cid == self.ids['primary']:
                if self.fault != 'no-marker':
                    (common/'primary-marker').write_text('fixture:pinned')
                return (cid+'\n').encode()
            assert self.objects[self.ids['primary']]['State']['Status'] == 'running'
            if self.fault == 'linked-failed':
                self.objects[cid]['State'].update(Status='exited', ExitCode=1)
                return b''
            (common/'linked-marker').write_text('fixture:linked')
            (self.root/'linked/linked-file').write_text('fixture')
            self.objects[cid]['State']['Status'] = 'exited'
            self.objects[self.ids['primary']]['State']['Status'] = 'exited'
            return b''
        if args[:2] == ('container', 'wait'):
            assert self.objects[args[2]]['State']['Status'] == 'exited'
            return b'0\n'
        if args[0] == 'rm':
            if self.fault == 'lost-removal':
                raise RuntimeError('unknown removal reply')
            del self.objects[args[1]]
            return (args[1]+'\n').encode()
        if args[:2] == ('container', 'ls'):
            assert args == ('container', 'ls', '--all', '--no-trunc', '--filter', args[5], '--format', '{{.ID}}')
            assert args[5].removeprefix('id=') not in self.objects
            return b''
        raise AssertionError(args)


class NestedGitTests(unittest.TestCase):
    def run_fixture(self, root, fault=None):
        docker = DockerDouble(root, fault)
        report = {}
        if fault:
            with self.assertRaises(RuntimeError):
                probe.attempt(docker, root, 'fixture', report, lambda: None, helpers,
                              timeout=0 if fault == 'no-marker' else 20)
        else:
            probe.attempt(docker, root, 'fixture', report, lambda: None, helpers)
        return docker, report

    def test_exact_nested_and_external_layout_and_removal(self):
        compile(probe.GUEST, '<fixture guest>', 'exec')
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            docker, report = self.run_fixture(root)
            self.assertEqual(report['result'], 'passed')
            self.assertEqual(report['removed'], [docker.ids['linked'], docker.ids['primary']])
            self.assertFalse(docker.objects)
            for role in ('primary', 'linked'):
                created = next(o for o in report['observations'] if o['id'] == docker.ids[role])
                expected = [(str(p), str(p)) for p in (root/role, root/'primary/.git')]
                self.assertEqual([(m['Source'], m['Target']) for m in created['configured']], expected)
                self.assertEqual([(m['Source'].removeprefix('/host_mnt'), m['Destination'])
                                  for m in created['resolved']], expected)
            primary_running = next(i for i, o in enumerate(report['observations'])
                                   if o['id'] == docker.ids['primary'] and o['status'] == 'running')
            linked_created = next(i for i, o in enumerate(report['observations'])
                                  if o['id'] == docker.ids['linked'] and o['status'] == 'created')
            self.assertLess(primary_running, linked_created)

    def test_refuses_incomplete_start_or_inventory_without_cleanup(self):
        for fault in ('inventory', 'no-marker'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as d:
                docker, report = self.run_fixture(Path(d).resolve(), fault)
                self.assertNotEqual(report.get('result'), 'passed')
                self.assertFalse(any(c[0] == 'rm' for c in docker.calls))
                self.assertEqual(len(docker.objects), 1)
                if fault == 'inventory':
                    self.assertFalse(any(c[0] == 'start' for c in docker.calls))

    def test_failed_linked_witness_retains_both_consumers(self):
        with tempfile.TemporaryDirectory() as d:
            docker, report = self.run_fixture(Path(d).resolve(), 'linked-failed')
            self.assertEqual(len(docker.objects), 2)
            self.assertFalse(any(c[0] == 'rm' for c in docker.calls))
            self.assertNotEqual(report.get('result'), 'passed')

    def test_lost_removal_is_not_retried(self):
        with tempfile.TemporaryDirectory() as d:
            docker, report = self.run_fixture(Path(d).resolve(), 'lost-removal')
            self.assertEqual([c for c in docker.calls if c[0] == 'rm'], [('rm', docker.ids['linked'])])
            self.assertNotEqual(report.get('result'), 'passed')


if __name__ == '__main__':
    unittest.main()
