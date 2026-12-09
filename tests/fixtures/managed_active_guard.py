# Appended to the generated managed fake CLI. No Docker is invoked here.
from pathlib import Path
import csv
import select
import signal
import time

root = Path(sys.argv[0]).parent
base = root / 'account/.pithos-worktree-admission-v1'
image_id = 'sha256:' + 'a' * 64
holder, rules, pi = ('a' * 64, 'b' * 64, 'd' * 64)


def manifest():
    directory = 'runtime-manifest' if (root / 'home-final-pi').exists() else 'run'
    return json.loads((root / directory / 'resources.json').read_text())


def parent():
    return next(r for r in manifest()['resources'] if r['request_id'] == 'runtime-pi-v1')


def record():
    return json.loads((base / 'guards' / manifest()['pi_guard']['holder_claim'] / 'state').read_text())


def receipt(claim):
    return (base / 'registry/uses/receipts' / claim).read_bytes()


def member_path(cid):
    return root / ('container-' + cid[0] + '.json')


def load(cid):
    return json.loads(member_path(cid).read_text())


def save(cid, value):
    member_path(cid).write_text(json.dumps(value))


def option(flag):
    return args[args.index(flag) + 1]


def state(status):
    return dict(Status=status, Running=status == 'running', Paused=False,
                Restarting=False, Dead=False, OOMKilled=False, Error='', ExitCode=0)


if args[:2] == ['volume', 'ls']:
    print(json.dumps('pi-home'))
if args[:2] == ['volume', 'inspect']:
    value = dict(name='pi-home', driver='local', scope='local', options=None, created_at='fixture')
    if 'mountpoint' in args[3]:
        value['mountpoint'] = '/var/lib/docker/volumes/pi-home/_data'
    print(json.dumps(value))
if args[:2] == ['network', 'inspect']:
    assert args[-1] in ('bridge', 'c' * 64)
    print(json.dumps(dict(Name='bridge', Id='c' * 64, Driver='bridge', Scope='local')))

if args[0] == 'create':
    guard_claim = next((a.split('=', 1)[1] for a in args if a.startswith('io.pithos.guard.claim=')), None)
    if guard_claim:
        cur = record()
        is_rules = args[-1] == 'apply'
        cid = rules if is_rules else holder
        assert not member_path(cid).exists()
        debt = manifest()['pi_guard']
        assert manifest()['version'] == 2 and not debt['settled']
        assert not any(r['request_id'] == 'runtime-pi-v1' for r in manifest()['resources'])
        if is_rules:
            assert cur['rules']['claim'] == guard_claim
            assert cur['rules']['state']['phase']['phase'] == 'create_open'
            assert load(holder)['State']['Running']
        else:
            assert debt['holder_claim'] == guard_claim and cur['holder']['phase']['phase'] == 'create_open'
        assert receipt(guard_claim) == b'creating-v1\n'
        entrypoint = '/usr/bin/python3' if is_rules else '/bin/cat'
        command = args[args.index(image_id) + 1:]
        config = dict(Image=image_id, User='0:0' if is_rules else '501:20', Entrypoint=[entrypoint],
                      Cmd=command if is_rules else None, Tty=False, OpenStdin=True, StdinOnce=True,
                      AttachStdin=True, AttachStdout=True, AttachStderr=True, Volumes=None,
                      Labels={'io.pithos.guard.claim': guard_claim})
        host = dict(RestartPolicy=dict(Name='no', MaximumRetryCount=0), AutoRemove=False,
                    ReadonlyRootfs=True, Privileged=False, CapDrop=['ALL'],
                    CapAdd=['NET_ADMIN'] if is_rules else None, SecurityOpt=['no-new-privileges'],
                    PublishAllPorts=False, PidMode='', IpcMode='private', UsernsMode='',
                    Memory=0 if is_rules else 67108864, PidsLimit=0 if is_rules else 32,
                    NetworkMode='container:' + holder if is_rules else 'bridge',
                    Tmpfs={'/run': ''} if is_rules else None, Mounts=None, ExtraHosts=None)
        save(cid, dict(Id=cid, Name='/' + option('--name'), Image=image_id, Config=config,
                       HostConfig=host, Mounts=[], Path=entrypoint, Args=command,
                       State=state('created'), NetworkSettings=dict(Networks={} if is_rules else
                       {'bridge': dict(NetworkID='', Aliases=None)})))
        print(cid)
    else:
        if (root / 'home-final-pi').exists():
            (root / 'home-final-pi-create-dispatched').touch()
        r = parent()
        op = r['spec']['operation']
        assert r['name'] == option('--name') and not r['local_reaped'] and r['observed_id'] is None
        assert op['holder'] == holder and op['guard_claim'] == manifest()['pi_guard']['holder_claim']
        assert receipt(op['mount_claim']) == b'creating-v1\n'
        assert record()['consumer']['claim'] == op['mount_claim'] and not record()['consumer_closed']
        assert record()['rules']['state']['settled'] and (root / 'canary').exists()
        assert load(holder)['State']['Running'] and option('--network') == 'container:' + holder
        mounts, configured = [], []
        for i, arg in enumerate(args):
            if arg != '--mount':
                continue
            v = dict((p.split('=', 1) + [''])[:2] for p in next(csv.reader([args[i + 1]])))
            kind, source, dest = v['type'], v['source'], v['target']
            ro = 'readonly' in v
            m = dict(Type=kind, Source=source, Destination=dest, RW=not ro, Propagation='rprivate', Mode='')
            h = dict(Type=kind, Source=source, Target=dest, ReadOnly=ro)
            if kind == 'volume':
                assert source == 'pi-home' and 'volume-nocopy' in v
                m.update(Name=source, Driver='local', Propagation='', Source='/var/lib/docker/volumes/pi-home/_data')
                h['VolumeOptions'] = dict(NoCopy=True)
            mounts.append(m)
            configured.append(h)
        config = dict(Image=image_id, User=option('--user'), Entrypoint=['/usr/local/bin/entrypoint.sh'],
                      Cmd=['pi'], Labels=dict(args[i + 1].split('=', 1) for i, a in enumerate(args) if a == '--label'),
                      Volumes=None, Tty=True, OpenStdin=True, AttachStdin=True, AttachStdout=True,
                      AttachStderr=True, StdinOnce=True, WorkingDir=option('--workdir'))
        host = dict(NetworkMode='container:' + holder, RestartPolicy=dict(Name='no', MaximumRetryCount=0),
                    ReadonlyRootfs=False, Privileged=False, AutoRemove=False, CapDrop=['ALL'],
                    SecurityOpt=['no-new-privileges'], PidMode='', IpcMode='private', UsernsMode='', Mounts=configured)
        save(pi, dict(Id=pi, Name='/' + r['name'], Image=image_id, Config=config, HostConfig=host, Mounts=mounts, State=state('created')))
        print(pi)

if args[:2] == ['container', 'inspect']:
    cid = args[-1]
    value = load(cid)
    if cid == pi:
        assert parent()['observed_id'] == pi
        print(json.dumps(dict(id=pi, name=value['Name'], image=image_id, config=value['Config'],
                              host=value['HostConfig'], mounts=value['Mounts'], state=value['State'])))
    else:
        if cid == holder and (root / 'holder-inspection-loss').exists():
            sys.exit(1)
        if cid == holder and (root / 'drop-home-before-guard-attach').exists() and record()['holder']['phase']['phase'] == 'created_closed':
            observed = root / 'home-guard-created-inspected'
            if observed.exists():
                (root / 'runtime-manifest/managed-home-v1.json').unlink()
                (root / 'drop-home-before-guard-attach').unlink()
            else:
                observed.touch()
        if cid == holder and (root / 'drop-home-before-holder-removal-open').exists() and record()['holder']['phase']['phase'] == 'closed':
            (root / 'runtime-manifest/managed-home-v1.json').unlink()
            (root / 'drop-home-before-holder-removal-open').unlink()
        print(json.dumps(value))

if args[0] == 'exec':
    assert args[1:3] == ['-i', holder] and load(holder)['State']['Running']
    if args[-1] == 'discover':
        if (root / 'drop-home-before-guard-rules').exists():
            (root / 'runtime-manifest/managed-home-v1.json').unlink()
            (root / 'drop-home-before-guard-rules').unlink()
        print(json.dumps(dict(names={'host.docker.internal': ['192.0.2.1']}, nameservers=[], gateways=[])))
    else:
        assert args[-1] == 'probe' and record()['rules']['state']['settled']
        assert json.load(sys.stdin)['targets']
        (root / 'canary').touch()
        print(json.dumps(dict(reached=[])))

if args[0] == 'start':
    cid = args[-1]
    assert args == ['start', '-ai', cid]
    value = load(cid)
    if cid == holder:
        assert record()['holder']['phase'] == dict(phase='attach_open', id=holder)
        value['State'] = state('running')
        value['NetworkSettings']['Networks']['bridge']['NetworkID'] = 'c' * 64
        save(cid, value)
        while not select.select([sys.stdin], [], [], .02)[0]:
            if (root / 'holder-early-exit').exists():
                value['State'] = state('exited')
                save(cid, value)
                if (root / 'holder-delayed-drain').exists():
                    import subprocess
                    subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(0.5)'], stdin=subprocess.DEVNULL)
                (root / 'holder-lost').touch()
                sys.exit(3)
        assert sys.stdin.buffer.read() == b''
        r = next((r for r in manifest()['resources'] if r['request_id'] == 'runtime-pi-v1'), None)
        assert r is None or r['local_reaped'] and r['removed'] and r['mount_settled']
        (root / 'holder-eof').touch()
        value['State'] = state('exited')
        save(cid, value)
    elif cid == rules:
        assert record()['rules']['state']['phase'] == dict(phase='attach_open', id=rules)
        assert set(json.load(sys.stdin)) == {'v4', 'v6'} and load(holder)['State']['Running']
        value['State'] = state('exited')
        save(cid, value)
    else:
        if (root / 'home-final-pi').exists():
            (root / 'home-final-pi-attach-dispatched').touch()
        assert cid == pi and not parent()['local_reaped'] and parent()['observed_id'] == pi
        assert load(holder)['State']['Running'] and record()['consumer']['claim'] == parent()['spec']['operation']['mount_claim']
        assert all(os.isatty(fd) for fd in (0, 1, 2)) and os.tcgetpgrp(0) == os.getpgrp()
        if (root / 'slow-pi').exists():
            value['State'] = state('running')
            save(cid, value)
            def stopped(signum, frame):
                value['State'] = state('exited')
                save(cid, value)
                sys.exit(0)
            signal.signal(signal.SIGTERM, stopped)
            signal.signal(signal.SIGINT, stopped)
            (root / 'pi-started').touch()
            while True:
                time.sleep(.02)
        (root / 'pi-started').touch()
        value['State'] = state('exited')
        save(cid, value)

if args[:2] == ['container', 'ls']:
    target = option('--filter')
    if target == 'volume=pi-home':
        assert not member_path(pi).exists()
    else:
        assert target.startswith('id=')
        cid = target[3:]
        assert cid in (holder, rules, pi)
        if member_path(cid).exists():
            print(json.dumps(cid) if args[-1] == '{{json .ID}}' else cid)
if args[:2] == ['container', 'rm']:
    cid = args[-1]
    assert args == ['container', 'rm', cid] and load(cid)['State']['Status'] in ('created', 'exited')
    if cid == holder:
        assert (load(holder)['State']['Status'] == 'created' or (root / 'holder-eof').exists() or (root / 'holder-lost').exists()) and record()['holder']['phase'] == dict(phase='removal_open', id=holder)
        assert record()['consumer_closed'] or record()['consumer'] is None
    elif cid == rules:
        assert record()['rules']['state']['phase'] == dict(phase='removal_open', id=rules)
        assert load(holder)['State']['Running']
    else:
        assert cid == pi and parent()['local_reaped'] and parent()['removal_open']
        assert (load(holder)['State']['Running'] or (root / 'holder-lost').exists()) and not (root / 'holder-eof').exists()
        if (root / 'home-final-pi').exists():
            with (root / 'home-pi-rm-attempts').open('a') as log:
                log.write(cid + '\n')
            if (root / 'home-pi-rm-noeffect').exists():
                sys.exit(1)
    member_path(cid).unlink()
    if cid == pi and (root / 'drop-home-after-pi-removal').exists():
        (root / 'runtime-manifest/managed-home-v1.json').unlink()
        (root / 'drop-home-after-pi-removal').unlink()
    (root / ('removed-' + cid[0])).touch()
