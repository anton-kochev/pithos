import tempfile
import unittest
from pathlib import Path

from container_lifetime import attempt, IMAGE


CID = 'a' * 64
TAG = 'b' * 32


class Fake:
    def __init__(self, root):
        self.root, self.state, self.starts, self.removes = root, None, 0, []
        self.after_list = lambda: None
        self.daemon = 'original'
        self.list_override = None
        self.fail_rm = False

    def __call__(self, *args):
        if args[0] == 'info':
            return (self.daemon + '\n').encode()
        if args[0] == 'create':
            assert '--pull=never' in args and '--network=none' in args and '--read-only' in args
            assert IMAGE in args and args[-1] == TAG
            self.state = 'created'
            (self.root / 'cid').write_bytes(CID.encode())
        elif args[:2] == ('container', 'inspect'):
            import json
            assert args[-1] == CID
            return json.dumps([dict(Id=CID, Image=IMAGE, Mounts=[], Config=dict(Labels={'dev.pithos.qualification': TAG}, Entrypoint=['/bin/echo'], Cmd=[TAG]), HostConfig=dict(NetworkMode='none', ReadonlyRootfs=True, AutoRemove=False, RestartPolicy={'Name': 'no'}), State=dict(Status=self.state, ExitCode=0))]).encode()
        elif args[0] == 'start':
            assert args == ('start', '--attach', CID)
            self.starts += 1
            self.state = 'exited'
            return (TAG + '\n').encode()
        elif args[0] == 'rm':
            self.removes.append(args)
            self.state = None
            if self.fail_rm:
                raise RuntimeError('lost reply')
        elif args[:2] == ('container', 'ls'):
            assert '--all' in args and '--no-trunc' in args and 'id=' + CID in args
            self.after_list()
            if self.list_override is not None:
                return self.list_override
            return ((CID + '\n') if self.state else '').encode()
        else:
            raise AssertionError(args)
        return (CID + '\n').encode()


class LifetimeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.cli = Fake(self.root)
        self.report = {}

    def run_probe(self):
        attempt(self.cli, self.root, TAG, 'original', self.report, lambda: None)

    def test_restart_and_remove_exact_id(self):
        self.run_probe()
        self.assertEqual(self.cli.starts, 2)
        self.assertEqual(self.cli.removes, [('rm', CID)])
        self.assertEqual(self.report['result'], 'removed')

    def test_post_listing_daemon_switch_refuses(self):
        def switch():
            if self.cli.state is None:
                self.cli.daemon = 'other'
        self.cli.after_list = switch
        with self.assertRaises(RuntimeError): self.run_probe()
        self.assertNotEqual(self.report.get('result'), 'removed')

    def test_malformed_listing_stops_before_removal(self):
        self.cli.list_override = b'\n'
        with self.assertRaises(RuntimeError): self.run_probe()
        self.assertFalse(self.cli.removes)

    def test_bad_create_receipt_or_unexpected_mount_never_starts(self):
        import json
        for problem in ('missing-receipt', 'different-id', 'mount'):
            with self.subTest(problem=problem):
                def inconsistent(*args):
                    out = self.cli(*args)
                    if args[0] == 'create' and problem == 'missing-receipt':
                        (self.root / 'cid').unlink()
                    if args[0] == 'create' and problem == 'different-id':
                        return b'c' * 64 + b'\n'
                    if args[:2] == ('container', 'inspect') and problem == 'mount':
                        obj, = json.loads(out)
                        obj['Mounts'] = [{'Destination': '/unexpected'}]
                        return json.dumps([obj]).encode()
                    return out
                with self.assertRaises((OSError, RuntimeError)):
                    attempt(inconsistent, self.root, TAG, 'original', self.report, lambda: None)
                self.assertEqual(self.cli.starts, 0)
                self.assertFalse(self.cli.removes)

    def test_lost_remove_reply_never_retries(self):
        self.cli.fail_rm = True
        with self.assertRaises(RuntimeError): self.run_probe()
        self.assertEqual(self.cli.removes, [('rm', CID)])
        self.assertNotEqual(self.report.get('result'), 'removed')


if __name__ == '__main__':
    unittest.main()
