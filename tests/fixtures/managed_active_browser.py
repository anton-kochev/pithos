# Additional generated fixture client; all IDs and state are local test data.
from pathlib import Path
import csv
import select
import signal
import time

root = Path(sys.argv[0]).parent
base = root / 'account/.pithos-worktree-admission-v1'
guard_image = 'sha256:' + 'a' * 64
browser_image = 'sha256:' + 'f' * 64
holder, rules, browser, network_id = ('a' * 64, 'b' * 64, 'd' * 64, 'c' * 64)
combined = (root / 'combined-services').exists()
pg_members = (holder, rules, browser)
second_members = ('e' * 64, '4' * 64, '5' * 64)
all_members = pg_members + (second_members if combined else ())
all_holders = (holder, second_members[0]) if combined else (holder,)
pi_holder, pi_rules, pi = ('6' * 64, '7' * 64, '8' * 64)
service_kind = 'postgres' if (root / 'postgres-fixture').exists() else 'browser'
service_alias = 'pithos-postgres' if service_kind == 'postgres' else 'browser'
pg_root = '/var/lib/postgresql/data'
combined_app = (root / 'combined-app').exists()
app_mode = (root / 'app-fixture').exists() or combined_app
app_pi = (root / 'app-pi').exists()
combined_app_first = ('f' * 64, '9' * 64, '0' * 64)
combined_app_second = ('fa' * 32, '9a' * 32, '0a' * 32)
if app_mode and not combined_app:
    service_kind = 'app'
    browser_image = 'sha256:' + '3' * 64
    service_alias = (root / 'app-host').read_text()
    entries = [e['debt'] for e in json.loads((root / 'run/resources.json').read_text()).get('guard_debts', []) if e['kind'] == 'app']
    active = [e for e in entries if not e['settled']]
    assert len(active) <= 1
    if len(entries) == 2 and active:
        holder, rules, browser = second_members
    all_members = pg_members + second_members
    all_holders = (pg_members[0], second_members[0])


def manifest():
    return json.loads((root / 'run/resources.json').read_text())


def debt(kind=None):
    kind = kind or service_kind
    saved = manifest()
    if kind == 'pi' and saved.get('pi_guard'):
        return saved['pi_guard']
    return next(e['debt'] for e in saved['guard_debts'] if e['kind'] == kind and (kind != 'app' or not e['debt']['settled']))


def parent(kind=None):
    return next(r for r in manifest()['resources'] if r['request_id'] == debt(kind)['request'])


def record(kind=None):
    return json.loads((base / 'guards' / debt(kind)['holder_claim'] / 'state').read_text())


def receipt(claim):
    return (base / 'registry/uses/receipts' / claim).read_bytes()


def path(cid):
    return root / ('container-' + (cid[:2] if cid in combined_app_second else cid[0]) + '.json')


def load(cid):
    return json.loads(path(cid).read_text())


def save(cid, value):
    path(cid).write_text(json.dumps(value))


def option(flag):
    return args[args.index(flag) + 1]


def labels():
    return dict(args[i + 1].split('=', 1) for i, a in enumerate(args) if a == '--label')


def state(status):
    return dict(Status=status, Running=status == 'running', Paused=False,
                Restarting=False, Dead=False, OOMKilled=False, Error='', ExitCode=0)


# Combined fixtures route each actual operation to its own role and exact ID.
# Preserve the original single-service IDs and observation markers.
if combined:
    second = False
    if args[0] == 'create':
        entry = next((e['debt'] for e in manifest().get('guard_debts', []) if e['kind'] == 'browser'), None)
        if entry:
            claim = next((a.split('=', 1)[1] for a in args if a.startswith('io.pithos.guard.claim=')), None)
            rule = record('browser')['rules']
            second = claim == entry['holder_claim'] or (claim and rule and claim == rule['claim']) or option('--name') == entry['name']
    elif args[:2] == ['image', 'inspect']:
        second = args[-1] == browser_image
    elif args[:2] == ['container', 'ls']:
        second = option('--filter')[3:] in second_members
    elif args[0] == 'exec':
        second = args[2] in second_members
    else:
        second = args[-1] in second_members
    if second:
        holder, rules, browser = second_members
        service_kind, service_alias = 'browser', 'browser'
    else:
        service_kind, service_alias = 'postgres', 'pithos-postgres'
        browser_image = 'sha256:' + '9' * 64
if combined_app:
    all_members += combined_app_first + combined_app_second
    all_holders += (combined_app_first[0], combined_app_second[0])
    app_entries = [e['debt'] for e in manifest().get('guard_debts', []) if e['kind'] == 'app']
    current_app = next((e for e in app_entries if not e['settled']), None)
    app_members = combined_app_second if len(app_entries) == 2 else combined_app_first
    route_app = False
    if args[0] == 'create' and current_app:
        claim = next((a.split('=', 1)[1] for a in args if a.startswith('io.pithos.guard.claim=')), None)
        rule = record('app')['rules']
        route_app = claim == current_app['holder_claim'] or (claim and rule and claim == rule['claim']) or option('--name') == current_app['name']
    elif args[:2] == ['image', 'inspect']:
        route_app = args[-1] == 'sha256:' + '3' * 64
    elif args[:2] == ['container', 'ls']:
        route_app = option('--filter')[3:] in app_members
    elif args[0] == 'exec':
        route_app = args[2] in app_members
    else:
        route_app = args[-1] in app_members
    if route_app:
        holder, rules, browser = app_members
        service_kind, service_alias = 'app', (root / 'app-host').read_text()
        browser_image = 'sha256:' + '3' * 64
if combined or combined_app:
    with (root / 'fixture-calls').open('a') as stream:
        stream.write(args[0] + '\n')
canary_marker = 'browser-canary' if combined and service_kind == 'browser' else 'canary'
eof_marker = 'browser-holder-eof' if combined and service_kind == 'browser' else 'holder-eof'
lost_marker = 'browser-holder-lost' if combined and service_kind == 'browser' else 'holder-lost'
early_exit_marker = 'postgres-holder-early-exit' if combined and service_kind == 'postgres' else 'browser-holder-early-exit'
second_app = service_kind == 'app' and holder in (second_members[0], combined_app_second[0])
if combined_app and service_kind == 'app':
    canary_marker, eof_marker, lost_marker = 'app-canary', 'app-holder-eof', 'app-holder-lost'
    early_exit_marker = 'app-holder-early-exit'
if second_app:
    canary_marker = 'second-app-canary'
    eof_marker = 'second-app-holder-eof'
started_marker = ('second-app' if second_app else service_kind) + '-started'
stopped_marker = ('second-app' if second_app else service_kind) + '-stopped'


def assert_preceding_services():
    if app_pi:
        return
    for h, _, service in (pg_members, second_members) if combined else (pg_members,):
        assert load(h)['State']['Running'] and load(service)['State']['Running']


def assert_postgres_before_browser():
    if combined and service_kind == 'browser':
        assert load(pg_members[0])['State']['Running'] and load(pg_members[2])['State']['Running']


if args[:2] == ['volume', 'ls']:
    print(json.dumps('pi-home'))
if args[:2] == ['volume', 'inspect']:
    value = dict(name='pi-home', driver='local', scope='local', options=None, created_at='fixture')
    if 'mountpoint' in args[3]:
        value['mountpoint'] = '/var/lib/docker/volumes/pi-home/_data'
    print(json.dumps(value))

# The second guard has its own IDs, claims, actual held client and parent.
# Route only its fixed operations here; the Browser path below is unchanged.
pi_debt = manifest().get('pi_guard') or next((e['debt'] for e in manifest().get('guard_debts', []) if e['kind'] == 'pi'), None)
if pi_debt and args[0] == 'create':
    claim = next((a.split('=', 1)[1] for a in args if a.startswith('io.pithos.guard.claim=')), None)
    cur = record('pi')
    is_rules = claim and cur['rules'] and cur['rules']['claim'] == claim
    if claim == pi_debt['holder_claim'] or is_rules:
        cid = pi_rules if is_rules else pi_holder
        assert not path(cid).exists() and not pi_debt['settled']
        assert_preceding_services()
        if not app_pi:
            assert parent()['local_reaped']
        assert receipt(claim) == b'creating-v1\n'
        member = cur['rules']['state'] if is_rules else cur['holder']
        assert member['phase']['phase'] == 'create_open'
        if is_rules:
            assert load(pi_holder)['State']['Running']
        entrypoint = '/usr/bin/python3' if is_rules else '/bin/cat'
        command = args[args.index(guard_image) + 1:]
        config = dict(Image=guard_image, User='0:0' if is_rules else '501:20', Entrypoint=[entrypoint],
                      Cmd=command if is_rules else None, Tty=False, OpenStdin=True, StdinOnce=True,
                      AttachStdin=True, AttachStdout=True, AttachStderr=True, Volumes=None,
                      Labels={'io.pithos.guard.claim': claim})
        network = load(network_id)['name']
        host = dict(RestartPolicy=dict(Name='no', MaximumRetryCount=0), AutoRemove=False,
                    ReadonlyRootfs=True, Privileged=False, CapDrop=['ALL'],
                    CapAdd=['NET_ADMIN'] if is_rules else None, SecurityOpt=['no-new-privileges'],
                    PublishAllPorts=False, PidMode='', IpcMode='private', UsernsMode='',
                    Memory=0 if is_rules else 67108864, PidsLimit=0 if is_rules else 32,
                    NetworkMode='container:' + pi_holder if is_rules else network,
                    Tmpfs={'/run': ''} if is_rules else None, Mounts=None, ExtraHosts=None)
        save(cid, dict(Id=cid, Name='/' + option('--name'), Image=guard_image, Config=config,
                       HostConfig=host, Mounts=[], Path=entrypoint, Args=command,
                       State=state('created'), NetworkSettings=dict(Networks={} if is_rules else
                       {network: dict(NetworkID=network_id, Aliases=['pithos-app'])})))
        print(cid)
        sys.exit(0)
    if not claim and option('--name') == pi_debt['name']:
        r = parent('pi')
        op = r['spec']['operation']
        assert r['name'] == option('--name') and not r['local_reaped'] and r['observed_id'] is None
        assert op['holder'] == pi_holder and op['guard_claim'] == pi_debt['holder_claim']
        assert receipt(op['mount_claim']) == b'creating-v1\n' and cur['consumer']['claim'] == op['mount_claim']
        assert cur['rules']['state']['settled'] and (root / 'pi-canary').exists()
        assert load(pi_holder)['State']['Running']
        assert_preceding_services()
        assert option('--network') == 'container:' + pi_holder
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
        config = dict(Image=guard_image, User=option('--user'), Entrypoint=['/usr/local/bin/entrypoint.sh'],
                      Cmd=['pi'], Labels=labels(), Volumes=None, Tty=True, OpenStdin=True, AttachStdin=True,
                      AttachStdout=True, AttachStderr=True, StdinOnce=True, WorkingDir=option('--workdir'))
        host = dict(NetworkMode='container:' + pi_holder, RestartPolicy=dict(Name='no', MaximumRetryCount=0),
                    ReadonlyRootfs=False, Privileged=False, AutoRemove=False, CapDrop=['ALL'],
                    SecurityOpt=['no-new-privileges'], PidMode='', IpcMode='private', UsernsMode='', Mounts=configured)
        save(pi, dict(Id=pi, Name='/' + r['name'], Image=guard_image, Config=config, HostConfig=host, Mounts=mounts, State=state('created')))
        print(pi)
        sys.exit(0)
if args[:2] == ['container', 'inspect'] and args[-1] in (pi_holder, pi_rules, pi):
    cid = args[-1]
    value = load(cid)
    if cid == pi:
        assert parent('pi')['observed_id'] == pi
        if (root / 'app-pi-late-observation').exists():
            app = next((r for r in manifest()['resources'] if r['request_id'] == 'app-one'), None)
            if app and app['observed_id'] and not app['local_reaped']:
                value['State'] = state('exited')
        print(json.dumps(dict(id=pi, name=value['Name'], image=guard_image, config=value['Config'],
                              host=value['HostConfig'], mounts=value['Mounts'], state=value['State'])))
    else:
        print(json.dumps(value))
    sys.exit(0)
if args[0] == 'exec' and args[2] == pi_holder:
    assert load(pi_holder)['State']['Running']
    assert_preceding_services()
    if args[-1] == 'discover':
        print(json.dumps(dict(names={'host.docker.internal': ['192.0.2.1']}, nameservers=[], gateways=[])))
    else:
        assert args[-1] == 'probe' and record('pi')['rules']['state']['settled']
        assert json.load(sys.stdin)['targets']
        (root / 'pi-canary').touch()
        print(json.dumps(dict(reached=[])))
    sys.exit(0)
if args[0] == 'start' and args[-1] in (pi_holder, pi_rules, pi):
    cid = args[-1]
    value = load(cid)
    if cid == pi_holder:
        assert args == ['start', '-ai', cid] and record('pi')['holder']['phase'] == dict(phase='attach_open', id=cid)
        value['State'] = state('running')
        save(cid, value)
        while not select.select([sys.stdin], [], [], .02)[0]:
            time.sleep(.01)
        assert sys.stdin.buffer.read() == b''
        r = next((r for r in manifest()['resources'] if r['request_id'] == pi_debt['request']), None)
        assert r is None or r['local_reaped'] and r['removed'] and r['mount_settled']
        (root / 'pi-holder-eof').touch()
    elif cid == pi_rules:
        assert args == ['start', '-ai', cid] and record('pi')['rules']['state']['phase'] == dict(phase='attach_open', id=cid)
        assert set(json.load(sys.stdin)) == {'v4', 'v6'} and load(pi_holder)['State']['Running']
    else:
        assert args == ['start', '-ai', cid] and not parent('pi')['local_reaped']
        assert all(os.isatty(fd) for fd in (0, 1, 2)) and os.tcgetpgrp(0) == os.getpgrp()
        assert load(pi_holder)['State']['Running']
        assert_preceding_services()
        if (root / 'slow-pi-pair').exists():
            value['State'] = state('running')
            save(cid, value)
            def stopped(signum, frame):
                value['State'] = state('exited')
                save(cid, value)
                sys.exit(0)
            signal.signal(signal.SIGTERM, stopped)
            signal.signal(signal.SIGINT, stopped)
            (root / 'pi-started').touch()
            while not (root / 'pi-fixture-exit').exists():
                if (root / 'pi-local-only-exit').exists():
                    (root / 'pi-local-exiting').touch()
                    sys.exit(0)
                time.sleep(.02)
        (root / 'pi-started').touch()
    value['State'] = state('exited')
    save(cid, value)
    sys.exit(0)
if args[:2] == ['container', 'ls']:
    target = option('--filter')
    if target == 'volume=pi-home':
        assert not path(pi).exists()
        sys.exit(0)
    cid = target[3:]
    if cid in (pi_holder, pi_rules, pi):
        if path(cid).exists():
            print(json.dumps(cid) if args[-1] == '{{json .ID}}' else cid)
        sys.exit(0)
if args[:2] == ['container', 'rm'] and args[-1] in (pi_holder, pi_rules, pi):
    cid = args[-1]
    assert args == ['container', 'rm', cid] and load(cid)['State']['Status'] in ('created', 'exited')
    if cid == pi_holder:
        assert (root / 'pi-holder-eof').exists() and record('pi')['holder']['phase'] == dict(phase='removal_open', id=cid)
        assert record('pi')['consumer_closed'] or record('pi')['consumer'] is None
    elif cid == pi_rules:
        assert record('pi')['rules']['state']['phase'] == dict(phase='removal_open', id=cid) and load(pi_holder)['State']['Running']
    else:
        assert parent('pi')['local_reaped'] and parent('pi')['removal_open'] and load(pi_holder)['State']['Running']
        assert not (root / 'pi-holder-eof').exists()
        if app_pi:
            assert not any(path(member).exists() for member in all_members)
        else:
            assert all(load(service)['State']['Running'] for _, _, service in ((pg_members, second_members) if combined else (pg_members,)))
            if combined_app:
                # A prospective App guard without a consumer row may be
                # settled after the predecessors. A created App may not.
                if current_app and not any(r['request_id'] == current_app['request'] for r in manifest()['resources']):
                    assert not path(app_members[2]).exists()
                else:
                    assert not any(path(member).exists() for member in combined_app_first + combined_app_second)
    path(cid).unlink()
    (root / ('removed-' + cid[0])).touch()
    sys.exit(0)

if not app_mode and (root / 'app-image-only').exists() and args[:2] == ['image', 'inspect'] and args[-1] == 'sha256:' + '3' * 64:
    print(json.dumps(dict(id=args[-1], volumes=None, labels={'io.pithos.broker.app.run': 'run-1', 'io.pithos.broker.app.logical': 'fixture'})))
if args[:2] == ['image', 'inspect'] and args[-1] == browser_image:
    if service_kind == 'app':
        print(json.dumps(dict(id=browser_image, volumes={'/data': {}} if (root / 'bad-image-volumes').exists() else None,
                              labels={'io.pithos.broker.app.run': 'run-1', 'io.pithos.broker.app.logical': 'fixture'})))
    elif service_kind == 'postgres':
        print(json.dumps(dict(id=browser_image, volumes={} if (root / 'bad-image-volumes').exists() else {pg_root: {}})))
    else:
        print(json.dumps(dict(id=browser_image, user=(root / 'browser-user').read_text(),
                              volumes=None, env=['HOME=/tmp/browser-home', 'USER=browser', 'LOGNAME=browser'],
                              labels={'io.pithos.broker.browser-fingerprint': (root / 'browser-fingerprint').read_text()})))
if args[:2] == ['network', 'create']:
    assert not path(network_id).exists()
    name = args[-1]
    save(network_id, dict(id=network_id, name=name, driver='bridge', scope='local', internal=False,
                         attachable=False, ingress=False, labels=labels(), containers={}))
    print(network_id)
if args[:2] == ['network', 'inspect']:
    if (root / 'network-observation-failure').exists():
        sys.exit(1)
    if args[3] == '{{json .}}' and (root / 'network-selection-failure').exists():
        sys.exit(1)
    net = load(network_id)
    assert args[-1] in (network_id, net['name'])
    if args[3] == '{{json .}}':
        print(json.dumps(dict(Name=net['name'], Id=network_id, Driver='bridge', Scope='local')))
    else:
        print(json.dumps(dict(net, containers={cid: {} for cid in all_holders + (pi_holder,) if path(cid).exists()})))
if args[0] == 'create':
    claim = next((a.split('=', 1)[1] for a in args if a.startswith('io.pithos.guard.claim=')), None)
    if claim:
        cur = record()
        is_rules = args[-1] == 'apply'
        cid = rules if is_rules else holder
        assert not path(cid).exists() and not debt()['settled']
        assert_postgres_before_browser()
        assert not any(r['request_id'] == debt()['request'] for r in manifest()['resources'])
        if is_rules:
            assert cur['rules']['claim'] == claim and cur['rules']['state']['phase']['phase'] == 'create_open'
            assert load(holder)['State']['Running']
        else:
            assert debt()['holder_claim'] == claim and cur['holder']['phase']['phase'] == 'create_open'
        assert receipt(claim) == b'creating-v1\n'
        entrypoint = '/usr/bin/python3' if is_rules else '/bin/cat'
        command = args[args.index(guard_image) + 1:]
        config = dict(Image=guard_image, User='0:0' if is_rules else '501:20', Entrypoint=[entrypoint],
                      Cmd=command if is_rules else None, Tty=False, OpenStdin=True, StdinOnce=True,
                      AttachStdin=True, AttachStdout=True, AttachStderr=True, Volumes=None,
                      Labels={'io.pithos.guard.claim': claim})
        network = load(network_id)['name']
        host = dict(RestartPolicy=dict(Name='no', MaximumRetryCount=0), AutoRemove=False,
                    ReadonlyRootfs=True, Privileged=False, CapDrop=['ALL'],
                    CapAdd=['NET_ADMIN'] if is_rules else None, SecurityOpt=['no-new-privileges'],
                    PublishAllPorts=False, PidMode='', IpcMode='private', UsernsMode='',
                    Memory=0 if is_rules else 67108864, PidsLimit=0 if is_rules else 32,
                    NetworkMode='container:' + holder if is_rules else network,
                    Tmpfs={'/run': ''} if is_rules else None, Mounts=None, ExtraHosts=None)
        save(cid, dict(Id=cid, Name='/' + option('--name'), Image=guard_image, Config=config,
                       HostConfig=host, Mounts=[], Path=entrypoint, Args=command,
                       State=state('created'), NetworkSettings=dict(Networks={} if is_rules else
                       {network: dict(NetworkID=network_id, Aliases=[service_alias])})))
        print(cid)
    elif service_kind == 'app':
        if app_pi or combined_app:
            assert load(pi_holder)['State']['Running'] and load(pi)['State']['Running']
        if combined_app:
            assert_preceding_services()
        r = parent()
        op = r['spec']['operation']
        claim = r['helper_mount_claim']
        assert not path(browser).exists() and receipt(claim) == b'creating-v1\n'
        assert not r['local_reaped'] and r['observed_id'] is None and r['name'] == option('--name')
        assert op['holder'] == holder and op['guard_claim'] == debt()['holder_claim']
        assert record()['consumer']['claim'] == claim and record()['rules']['state']['settled']
        assert (root / canary_marker).exists() and load(holder)['State']['Running']
        assert option('--network') == 'container:' + holder and '--restart=no' in args
        assert '--pull=never' in args and '-d' not in args and '--rm' not in args
        assert option('--user') == '65532:65532' and '--mount' not in args and '-v' not in args
        expected_tmpfs = 'rw,nosuid,nodev,size=256m,mode=1777'
        assert option('--tmpfs') == '/tmp:' + expected_tmpfs
        command = args[args.index(browser_image) + 1:]
        assert command == ['fixture-program']
        config = dict(Image=browser_image, User=option('--user'), Entrypoint=None,
                      Cmd=command, Labels=labels(), Volumes=None, Tty=False, OpenStdin=False, StdinOnce=False)
        host = dict(NetworkMode='container:' + holder, RestartPolicy=dict(Name='no', MaximumRetryCount=0),
                    ReadonlyRootfs=True, Privileged=False, AutoRemove=False, CapDrop=['ALL'], SecurityOpt=['no-new-privileges'],
                    PidMode='', IpcMode='private', UsernsMode='', Mounts=None,
                    PublishAllPorts=False, Tmpfs={'/tmp': expected_tmpfs}, Memory=1 << 30, PidsLimit=256)
        save(browser, dict(Id=browser, Name='/' + r['name'], Image=browser_image,
                           Config=config, HostConfig=host, Mounts=[], State=state('created')))
        print('unknown' if (root / 'lost-browser-id').exists() else browser)
    elif service_kind == 'postgres':
        r = parent()
        op = r['spec']['operation']
        claim = r['helper_mount_claim']
        assert not path(browser).exists() and receipt(claim) == b'creating-v1\n'
        assert not r['local_reaped'] and r['observed_id'] is None and r['name'] == option('--name')
        assert op['holder'] == holder and op['guard_claim'] == debt()['holder_claim']
        assert record()['consumer']['claim'] == claim and record()['rules']['state']['settled']
        assert (root / 'canary').exists() and load(holder)['State']['Running']
        assert option('--network') == 'container:' + holder and '--restart=no' in args
        assert '--pull=never' in args and '-d' not in args and '--rm' not in args
        assert option('--user') == '65532:65532'
        env_path = Path(option('--env-file'))
        assert env_path == root / 'run/postgres.env'
        env = env_path.read_text().splitlines()
        if (root / 'mismatch-postgres-env').exists():
            env = ['POSTGRES_PASSWORD=different_fixture' if row.startswith('POSTGRES_PASSWORD=') else row for row in env]
        expected_tmpfs = 'rw,nosuid,nodev,size=256m,mode=1777'
        assert option('--tmpfs') == '/tmp:' + expected_tmpfs
        target_rows = [dict((p.split('=', 1) + [''])[:2] for p in next(csv.reader([args[i + 1]]))) for i, arg in enumerate(args) if arg == '--mount']
        assert [row['destination'] for row in target_rows] == [pg_root, '/var/run/postgresql']
        assert all(row['type'] == 'tmpfs' and row['tmpfs-mode'] == '1777' for row in target_rows)
        configured = [dict(Type='tmpfs', Target=row['destination'], TmpfsOptions={'Mode': 0o1777}) for row in target_rows]
        mounts = [dict(Type='tmpfs', Source='', Destination=row['destination'], RW=True, Mode='', Propagation='') for row in target_rows]
        if (root / 'bad-browser-inventory').exists():
            configured[0]['TmpfsOptions']['Mode'] = 0o777
        limit = op.get('max_connections')
        command = args[args.index(browser_image) + 1:] or ['postgres']
        assert command == (['postgres', '-c', 'max_connections=' + str(limit)] if limit else ['postgres'])
        config = dict(Image=browser_image, User=option('--user'), Entrypoint=['docker-entrypoint.sh'],
                      Cmd=command, Labels=labels(), Volumes={pg_root: {}}, Env=env + ['PG_MAJOR=17'], Tty=False, OpenStdin=False, StdinOnce=False)
        host = dict(NetworkMode='container:' + holder, RestartPolicy=dict(Name='no', MaximumRetryCount=0),
                    ReadonlyRootfs=True, Privileged=False, AutoRemove=False, CapDrop=['ALL'], SecurityOpt=['no-new-privileges'],
                    PidMode='', IpcMode='private', UsernsMode='', Mounts=configured,
                    PublishAllPorts=False, Tmpfs={'/tmp': expected_tmpfs}, Memory=(2 if limit else 1) << 30,
                    PidsLimit=limit + 64 if limit else 256)
        save(browser, dict(Id=browser, Name='/' + r['name'], Image=browser_image,
                           Config=config, HostConfig=host, Mounts=mounts, State=state('created')))
        print('unknown' if (root / 'lost-browser-id').exists() else browser)
    else:
        r = parent()
        op = r['spec']['operation']
        claim = r['helper_mount_claim']
        assert not path(browser).exists() and receipt(claim) == b'creating-v1\n'
        assert not r['local_reaped'] and r['observed_id'] is None
        assert op['holder'] == holder and op['guard_claim'] == debt()['holder_claim']
        assert record()['consumer']['claim'] == claim and record()['rules']['state']['settled']
        assert (root / canary_marker).exists() and load(holder)['State']['Running']
        assert option('--network') == 'container:' + holder and '--restart=no' in args
        assert '--pull=never' in args and '-d' not in args and '--rm' not in args
        assert args[-1] == browser_image
        mount = dict((p.split('=', 1) + [''])[:2] for p in next(csv.reader([option('--mount')])))
        assert args.count('--mount') == 1 and mount['source'] == str(root / 'server.json')
        assert_postgres_before_browser()
        assert mount['target'] == '/run/pithos-browser/server.json' and 'readonly' in mount
        expected_tmpfs = 'rw,nosuid,nodev,size=512m,mode=1777'
        assert option('--tmpfs') == '/tmp:' + expected_tmpfs
        seccomp = option('--security-opt')
        assert seccomp == 'seccomp=' + str(root / 'seccomp.json')
        configured = [dict(Type='bind', Source=mount['source'], Target=mount['target'], ReadOnly=True)]
        mounts = [dict(Type='bind', Source=mount['source'], Destination=mount['target'], RW=False, Mode='', Propagation='rprivate')]
        if (root / 'bad-browser-inventory').exists():
            configured[0]['ReadOnly'] = False
        config = dict(Image=browser_image, User=option('--user'), Entrypoint=['/usr/bin/tini', '--', 'node', 'runtime/server.mjs'],
                      Cmd=None, Labels=labels(), Volumes=None, Tty=False, OpenStdin=False, StdinOnce=False)
        host = dict(NetworkMode='container:' + holder, RestartPolicy=dict(Name='no', MaximumRetryCount=0),
                    ReadonlyRootfs=True, Privileged=False, AutoRemove=False, CapDrop=['ALL'],
                    SecurityOpt=['no-new-privileges', 'seccomp=' + (root / 'seccomp.json').read_text()],
                    PidMode='', IpcMode='private', UsernsMode='', Mounts=configured,
                    PublishAllPorts=False, Tmpfs={'/tmp': expected_tmpfs}, ShmSize=512 << 20,
                    Memory=2 << 30, PidsLimit=512)
        save(browser, dict(Id=browser, Name='/' + r['name'], Image=browser_image,
                           Config=config, HostConfig=host, Mounts=mounts, State=state('created')))
        print('unknown' if (root / 'lost-browser-id').exists() else browser)
if app_mode and args[0] == 'logs':
    assert args == ['logs', '--tail', '200', browser]
    assert parent()['local_reaped'] and parent()['observed_id'] == browser
    assert receipt(parent()['helper_mount_claim']) == browser.encode()
    (root / 'app-logs-read').touch()
    print('fixture output')
    print('fixture stderr', file=sys.stderr)
if args[:2] == ['container', 'inspect']:
    cid = args[-1]
    value = load(cid)
    if cid == browser:
        assert parent()['observed_id'] == browser
        if combined and service_kind == 'postgres':
            row = next((r for r in manifest()['resources'] if r['request_id'] == 'browser'), None)
            entry = next((e for e in manifest().get('guard_debts', []) if e['kind'] == 'browser'), None)
            candidate = load(second_members[2]) if path(second_members[2]).exists() else None
            phase = ('before-guard' if entry is None else 'before-parent' if row is None else
                     ('before-promotion' if (root / 'browser-healthy-observed').exists() else 'after-start')
                     if candidate and candidate['State']['Running'] else
                     'before-barrier' if row['observed_id'] and row['local_reaped'] else
                     'after-barrier' if row['observed_id'] else 'creating')
            if (root / ('pg-observation-' + phase)).exists():
                value['State'] = state('exited')
        if combined and service_kind == 'browser' and value['State'].get('Health', {}).get('Status') == 'healthy':
            (root / 'browser-healthy-observed').touch()
        if combined_app and service_kind in ('postgres', 'browser'):
            app_row = next((r for r in manifest()['resources'] if current_app and r['request_id'] == current_app['request']), None)
            candidate = load(app_members[2]) if path(app_members[2]).exists() else None
            phase = ('before-guard' if current_app is None else 'before-parent' if app_row is None else
                     ('before-promotion' if (root / 'combined-app-healthy-observed').exists() else 'after-start')
                     if candidate and candidate['State']['Running'] else
                     'before-barrier' if app_row['observed_id'] and app_row['local_reaped'] else
                     'after-barrier' if app_row['observed_id'] else 'creating')
            if (root / ('app-observation-' + service_kind + '-' + phase)).exists():
                value['State'] = state('exited')
        if combined_app and service_kind == 'app' and value['State'].get('Health', {}).get('Status') == 'healthy':
            (root / 'combined-app-healthy-observed').touch()
        if combined and pi_debt:
            row = next((r for r in manifest()['resources'] if r['request_id'] == pi_debt['request']), None)
            phase = ('parent' if row is None else
                     'before-attach' if row['observed_id'] and row['local_reaped'] else
                     'after-attach-barrier' if row['observed_id'] else 'creating')
            if (root / ('pi-observation-' + service_kind + '-' + phase)).exists():
                value['State'] = state('exited')
        print(json.dumps(dict(id=browser, name=value['Name'], image=browser_image, config=value['Config'],
                              host=value['HostConfig'], mounts=value['Mounts'], state=value['State'])))
    else:
        print(json.dumps(value))
if args[0] == 'exec':
    assert args[1:3] == ['-i', holder] and load(holder)['State']['Running']
    if args[-1] == 'discover':
        print(json.dumps(dict(names={'host.docker.internal': ['192.0.2.1']}, nameservers=[], gateways=[])))
    else:
        assert args[-1] == 'probe' and record()['rules']['state']['settled']
        assert json.load(sys.stdin)['targets']
        (root / canary_marker).touch()
        print(json.dumps(dict(reached=[])))
if args[0] == 'start':
    cid = args[-1]
    value = load(cid)
    if cid == holder:
        assert args == ['start', '-ai', holder] and record()['holder']['phase'] == dict(phase='attach_open', id=holder)
        value['State'] = state('running')
        save(holder, value)
        while not select.select([sys.stdin], [], [], .02)[0]:
            if (root / early_exit_marker).exists():
                (root / lost_marker).touch()
                value['State'] = state('exited')
                save(holder,value)
                sys.exit(3)
            time.sleep(.01)
        assert sys.stdin.buffer.read() == b''
        r = next((r for r in manifest()['resources'] if r['request_id'] == debt()['request']), None)
        assert r is None or r['local_reaped'] and r['removed'] and r['mount_settled']
        (root / eof_marker).touch()
        value['State'] = state('exited')
        save(holder, value)
    elif cid == rules:
        assert args == ['start', '-ai', rules] and record()['rules']['state']['phase'] == dict(phase='attach_open', id=rules)
        assert set(json.load(sys.stdin)) == {'v4', 'v6'} and load(holder)['State']['Running']
        value['State'] = state('exited')
        save(rules, value)
    else:
        assert args == ['start', browser] and parent()['observed_id'] == browser and not parent()['local_reaped']
        assert_postgres_before_browser()
        if service_kind == 'app' and (app_pi or combined_app):
            assert load(pi_holder)['State']['Running'] and load(pi)['State']['Running']
            if combined_app:
                assert_preceding_services()
        assert not (root / started_marker).exists() and load(holder)['State']['Running']
        (root / started_marker).touch()
        if service_kind == 'postgres':
            value['State'] = state('created' if (root / 'postgres-created-after-start').exists() else 'running')
        else:
            value['State'] = dict(state('running'), Health={'Status': 'unhealthy' if (root / 'unhealthy-browser').exists() else 'healthy'})
        save(browser, value)
        if service_kind == 'app' and (root / 'defer-app-start-response').exists():
            while not (root / 'release-app-start-response').exists():
                time.sleep(.02)
        if (root / 'lost-start-response').exists():
            sys.exit(1)
        print(browser)
if args[:2] == ['container', 'ls']:
    cid = option('--filter')[3:]
    assert cid in (holder, rules, browser)
    if path(cid).exists():
        print(json.dumps(cid) if args[-1] == '{{json .ID}}' else cid)
if args[:2] == ['container', 'stop']:
    assert args == ['container', 'stop', '--time', '3', browser]
    assert parent()['local_reaped'] and parent()['browser_stop_open']
    assert receipt(parent()['helper_mount_claim']) == browser.encode()
    assert not (root / stopped_marker).exists() and not (root / eof_marker).exists()
    (root / stopped_marker).touch()
    value = load(browser)
    value['State'] = state('exited')
    if not (root / 'stop-noeffect').exists():
        save(browser, value)
if args[:2] == ['container', 'rm']:
    cid = args[-1]
    assert args == ['container', 'rm', cid] and load(cid)['State']['Status'] in ('created', 'exited')
    if cid == holder:
        assert ((root / eof_marker).exists() or (root / lost_marker).exists()) and record()['holder']['phase'] == dict(phase='removal_open', id=holder)
        assert record()['consumer_closed'] or record()['consumer'] is None
    elif cid == rules:
        assert record()['rules']['state']['phase'] == dict(phase='removal_open', id=rules)
        assert load(holder)['State']['Running']
    else:
        assert cid == browser and parent()['local_reaped'] and parent()['removal_open']
        assert (load(holder)['State']['Running'] or (root / lost_marker).exists()) and not (root / eof_marker).exists()
    path(cid).unlink()
    (root / ('removed-' + cid[0])).touch()
if args[:2] == ['network', 'ls']:
    if path(network_id).exists():
        print(json.dumps(network_id))
if args[:2] == ['network', 'rm']:
    assert args[-1] == network_id and not any(path(cid).exists() for cid in all_members + (pi_holder, pi_rules, pi))
    path(network_id).unlink()
