# Appended to the generated managed fake CLI. All IDs and files are local fixtures.
from pathlib import Path
import csv
import hashlib

root = Path(sys.argv[0]).parent
run = root / 'runtime-manifest'
base = root / 'account/.pithos-worktree-admission-v1'
ids = {kind: digit * 64 for kind, digit in zip(('provision', 'account', 'home', 'credential'), '1234')}
final_pi = (root / 'home-final-pi').exists()


def manifest():
    return json.loads((run / 'resources.json').read_text())


def home_held():
    home = json.loads((run / 'managed-home-v1.json').read_text())
    assert home['phase'] == 'held' and home['volume'] == 'pi-home'
    reference = home['marker']
    assert reference['exclusive'] and reference['claim'] == home['claim']
    assert Path(reference['root']) == base / 'home-leases'
    key = hashlib.sha256(home['volume'].encode()).hexdigest()
    marker = Path(reference['root']) / key / 'uses' / ('exclusive-' + home['claim'])
    assert marker.read_bytes() == b'pithos-exclusive-home-use-v1\noutstanding\n'
    identity = reference['identities'][-1]
    st = marker.stat()
    assert (st.st_dev, st.st_ino) == (identity['dev'], identity['ino'])
    return home


def option(flag):
    return args[args.index(flag) + 1]


def member(cid):
    return root / ('fixed-' + cid[0] + '.json')


def row(cid):
    kind = next(k for k, v in ids.items() if v == cid)
    return next(r for r in manifest()['resources'] if r['spec']['operation']['kind'] == kind)


def receipt(r):
    return (base / 'registry/uses/receipts' / r['helper_mount_claim']).read_bytes()


if args[0] == 'info':
    # The construction origin check comes before home acquisition.
    if final_pi and (root / 'drop-home-after-pi-attach-barrier').exists():
        if any(r['spec']['operation']['kind'] == 'pi' and r['observed_id'] is not None and not r['local_reaped'] for r in manifest()['resources']):
            (run / 'managed-home-v1.json').unlink(missing_ok=True)
            (root / 'drop-home-after-pi-attach-barrier').unlink()
    if final_pi and (root / 'drop-home-after-pi-removal-barrier').exists():
        if any(r['spec']['operation']['kind'] == 'pi' and r.get('removal_open', False) for r in manifest()['resources']):
            (run / 'managed-home-v1.json').unlink(missing_ok=True)
            (root / 'drop-home-after-pi-removal-barrier').unlink()
    if final_pi and (root / 'drop-home-before-pi-parent').exists() and (root / 'canary').exists():
        (run / 'managed-home-v1.json').unlink(missing_ok=True)
        (root / 'drop-home-before-pi-parent').unlink()
    if final_pi and (root / 'drop-home-before-pi-link').exists():
        if any(r['spec']['operation']['kind'] == 'pi' for r in manifest()['resources']):
            (run / 'managed-home-v1.json').unlink(missing_ok=True)
            (root / 'drop-home-before-pi-link').unlink()
    if final_pi and (root / 'drop-home-after-guard-create-barrier').exists():
        for state in (base / 'guards').glob('*/state'):
            if json.loads(state.read_text())['holder']['phase']['phase'] == 'create_open':
                (run / 'managed-home-v1.json').unlink(missing_ok=True)
                (root / 'drop-home-after-guard-create-barrier').unlink()
                break
    sys.exit(0)

with (root / 'home-fixture-observations').open('a') as log:
    log.write(args[0] + '\n')
# Boundary fault cases deliberately disable the fake CLI's independent home
# assertion. The real Rust dispatcher must refuse even when observations and
# the generated client itself would otherwise succeed.
if (root / 'skip-home-check').exists():
    home = json.loads((root / 'saved-home-fixture.json').read_text())
else:
    home = home_held()

if args[:2] == ['image', 'inspect']:
    # The common generated wrapper already emitted the image response.
    sys.exit(0)
if args[:2] == ['volume', 'ls']:
    print(json.dumps('pi-home'))
    sys.exit(0)
if args[:2] == ['volume', 'inspect']:
    assert args[-1] == 'pi-home'
    if '"labels"' in args[3]:
        print(json.dumps(dict(name='pi-home', labels={'io.pithos.broker.home': 'provisioned'})))
    else:
        value = dict(name='pi-home', driver='local', scope='local', options=None, created_at='fixture')
        if 'mountpoint' in args[3]:
            value['mountpoint'] = '/var/lib/docker/volumes/pi-home/_data'
            if (root / 'drop-home-after-start-barrier').exists():
                rows = manifest()['resources']
                if any(r['observed_id'] is not None and not r['local_reaped'] for r in rows):
                    (run / 'managed-home-v1.json').unlink(missing_ok=True)
                    (root / 'drop-home-after-start-barrier').unlink()
        print(json.dumps(value))
    sys.exit(0)

if args[0] == 'create' and any(r['name'] == option('--name') and r['spec']['operation']['kind'] in ids for r in manifest()['resources']):
    rows = manifest()['resources']
    r = next(r for r in rows if r['name'] == option('--name'))
    op = r['spec']['operation']
    kind = op['kind']
    cid = ids[kind]
    assert list(ids)[:len(rows)] == [r['spec']['operation']['kind'] for r in rows]
    assert all(previous['removed'] and previous['local_reaped'] and previous['mount_settled'] for previous in rows[:-1])
    assert r['selection'] == home['origin']['selection'] and r['daemon_id'] == home['origin']['daemon']
    assert r['helper_mount_claim'] != home['claim'] and receipt(r) == b'creating-v1\n'
    assert r['observed_id'] is None and not r['local_reaped'] and not member(cid).exists()
    assert '--pull=never' in args and '--network=none' in args and '--read-only' in args and '--rm' not in args
    mounts, configured = [], []
    for i, arg in enumerate(args):
        if arg != '--mount':
            continue
        values = dict((p.split('=', 1) + [''])[:2] for p in next(csv.reader([args[i + 1]])))
        typ, source, target = values['type'], values['source'], values['target']
        readonly = 'readonly' in values
        m = dict(Type=typ, Source=source, Destination=target, RW=not readonly, Mode='', Propagation='rprivate')
        h = dict(Type=typ, Source=source, Target=target, ReadOnly=readonly)
        if typ == 'volume':
            assert kind in ('home', 'provision') and source == 'pi-home' and target == '/home/pi'
            assert readonly == (kind == 'home') and ('volume-nocopy' in values) == (kind == 'home')
            m.update(Name=source, Driver='local', Propagation='', Source='/var/lib/docker/volumes/' + source + '/_data')
            if 'volume-nocopy' in values:
                h['VolumeOptions'] = dict(NoCopy=True)
        else:
            assert typ == 'bind' and kind == 'credential' and source == op['source']
            assert target == '/run/pithos-broker/client.json' and readonly
        mounts.append(m)
        configured.append(h)
    assert len(mounts) == (0 if kind == 'account' else 1)
    config = dict(Image=r['image'], User=option('--user'), Entrypoint=['/usr/bin/python3'],
                  Cmd=args[args.index(r['image']) + 1:], Labels=dict(args[i + 1].split('=', 1) for i, a in enumerate(args) if a == '--label'),
                  Volumes=None, Tty=False, OpenStdin=False, StdinOnce=False)
    host = dict(NetworkMode='none', RestartPolicy=dict(Name='no', MaximumRetryCount=0),
                ReadonlyRootfs=True, Privileged=False, AutoRemove=False, CapDrop=['ALL'], SecurityOpt=['no-new-privileges'],
                PidMode='', IpcMode='private', UsernsMode='', Mounts=configured)
    state = dict(Status='created', Running=False, Paused=False, Restarting=False, Error='', OOMKilled=False, Dead=False, ExitCode=0)
    member(cid).write_text(json.dumps(dict(id=cid, name='/' + r['name'], image=r['image'], config=config, host=host, mounts=mounts, state=state)))
    print('unconfirmed' if (root / 'fixed-lost-id').exists() else cid)
    sys.exit(0)

if args[:2] == ['container', 'inspect'] and args[-1] in ids.values():
    cid = args[-1]
    r = row(cid)
    assert r['observed_id'] == cid and receipt(r) == cid.encode()
    print(member(cid).read_text())
    sys.exit(0)
if args[0] == 'start' and args[-1] in ids.values():
    cid = args[-1]
    r = row(cid)
    assert args == ['start', '-a', cid] and r['observed_id'] == cid and not r['local_reaped']
    assert receipt(r) == cid.encode()
    value = json.loads(member(cid).read_text())
    assert value['state']['Status'] == 'created'
    value['state']['Status'] = 'exited'
    member(cid).write_text(json.dumps(value))
    (root / ('fixed-started-' + cid[0])).touch()
    sys.exit(0)
if args[:2] == ['container', 'ls'] and (not final_pi or option('--filter') == 'volume=pi-home' or option('--filter')[3:] in ids.values()):
    selected = option('--filter')
    if selected.startswith('volume='):
        assert selected == 'volume=pi-home'
        matches = [ids[k] for k in ('provision', 'home') if member(ids[k]).exists()]
        if final_pi and (root / 'container-d.json').exists():
            matches.append('d' * 64)
    elif selected.startswith('id='):
        cid = selected[3:]
        assert cid in ids.values()
        matches = [cid] if member(cid).exists() else []
    else:
        assert selected.startswith('name=^/') and selected.endswith('$')
        name = selected[len('name=^'): -1]
        matches = [cid for cid in ids.values() if member(cid).exists() and json.loads(member(cid).read_text())['name'] == name]
    for cid in matches:
        print(json.dumps(cid) if args[-1] == '{{json .ID}}' else cid)
    sys.exit(0)
if args[:2] == ['container', 'rm'] and args[-1] in ids.values():
    cid = args[-1]
    r = row(cid)
    assert args == ['container', 'rm', cid] and r['observed_id'] == cid and r['local_reaped'] and r['removal_open']
    assert receipt(r) == cid.encode()
    status = json.loads(member(cid).read_text())['state']['Status']
    assert status in ('created', 'exited')
    assert (root / ('fixed-started-' + cid[0])).exists() == (status == 'exited')
    with (root / 'fixed-rm-attempts').open('a') as log:
        log.write(cid + '\n')
    if (root / 'fixed-rm-noeffect').exists():
        sys.exit(1)
    member(cid).unlink()
    (root / ('fixed-removed-' + cid[0])).touch()
    sys.exit(0)

if not final_pi:
    raise AssertionError('unexpected prepared home fixture command: ' + repr(args[:2]))
# The appended existing guard/Pi fixture handles the other exact IDs.
