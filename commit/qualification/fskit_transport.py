"""Mac-only, operator-run FSKit transport probe. Never mount an existing checkout."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import secrets
import subprocess
import sys
import tempfile

from host_baseline import require, select_docker

PEER = Path(__file__).with_name('fskit_peer.py').resolve(strict=True)
IMAGE = 'ghcr.io/anton-kochev/pithos:base'
SUBSYSTEM = 'dev.pithos.qualification.fskit'


def require_virtual_share(answer):
    require(answer == 'no synchronized share', 'Cannot distinguish virtual file sharing from a synchronized copy; stopping')
    return answer


def witness(entries, bundle, tag):
    require(isinstance(entries, list), 'Malformed Mac log result')
    matches = []
    for event in entries:
        require(isinstance(event, dict) and isinstance(event.get('senderImagePath'), str), 'Malformed Mac log event')
        sender = Path(event['senderImagePath'])
        if (sender.parent == bundle / 'Contents/MacOS' and '..' not in sender.parts
                and event.get('eventType') == 'logEvent' and event.get('subsystem') == SUBSYSTEM
                and event.get('category') == 'create' and event.get('eventMessage') == tag):
            matches.append(event)
    require(matches, 'No matching create callback from the selected sample build; transport unconfirmed')
    return matches


def mount_rows(host, view):
    return [s for s in host('/sbin/mount').splitlines() if f' on {view} (' in s]


def unmount(host, view, report):
    require(report['container_state'] in ('not requested', 'removed'), 'Container not settled; leaving mount alone')
    require(mount_rows(host, view) == [report['mount_record']], 'Mount changed; leaving it alone')
    report['mount_state'] = 'unmount unconfirmed'
    host('/sbin/umount', str(view))
    require(not mount_rows(host, view), 'Unmount not confirmed')
    report['mount_state'] = 'unmounted'


def verify_container(c, view, image, user):
    host, cfg = c['HostConfig'], c['Config']
    allowed = (str(view), '/host_mnt' + str(view))  # This probe only runs on macOS.
    require(c['Image'] == image and c['State']['Status'] == 'created' and cfg['User'] == user
            and cfg['WorkingDir'] == '/scratch' and cfg['Entrypoint'] == ['/bin/sleep'] and cfg['Cmd'] == ['600']
            and not cfg.get('Volumes') and host['NetworkMode'] == 'none' and host['ReadonlyRootfs'] is True
            and host['Privileged'] is False and host['CapDrop'] == ['ALL']
            and host['SecurityOpt'] in (['no-new-privileges'], ['no-new-privileges:true'])
            and not any(host.get(k) for k in ('Binds', 'VolumesFrom', 'Tmpfs', 'CapAdd', 'Devices', 'DeviceRequests')),
            'Unexpected container configuration; not starting peer')
    configured, effective = host['Mounts'], c['Mounts']
    require(len(configured) == len(effective) == 1, 'Expected exactly one scratch bind')
    a, b = configured[0], effective[0]
    require(a['Type'] == b['Type'] == 'bind' and a['Source'] in allowed and b['Source'] in allowed
            and a['Target'] == b['Destination'] == '/scratch' and a.get('ReadOnly', False) is False
            and set(a) <= {'Type', 'Source', 'Target', 'ReadOnly'} and b['RW'] is True
            and b['Propagation'] == 'rprivate', 'Unexpected scratch bind source, destination or mode')


def use_container(query, view, image, user, report, save, body):
    require(re.fullmatch(r'sha256:[0-9a-f]{64}', image) and not any(c in str(view) for c in ',"\r\n'),
            'Expected an immutable local image and CSV-safe scratch mountpoint')
    name = 'pithos-fskit-' + secrets.token_hex(12)
    report.update(name=name, container_state='create unconfirmed')
    save()  # If create loses its reply, retain the name for manual inspection, never for deletion.
    cid = query('create', '--name=' + name, '--pull=never', '--network=none', '--read-only', '--cap-drop=ALL',
                '--no-healthcheck', '--security-opt=no-new-privileges', '--user=' + user, '--pids-limit=64',
                '--memory=256m', '--mount', f'type=bind,src={view},dst=/scratch', '--workdir=/scratch',
                '--entrypoint=/bin/sleep', image, '600')
    require(re.fullmatch('[a-f0-9]{64}', cid), 'Unconfirmed container ID')
    report.update(cid=cid, container_state='ownership unconfirmed')
    save()
    c, = json.loads(query('inspect', cid))
    require(c['Id'] == cid and c['Name'] == '/' + name and c['Image'] == image, 'Container ownership not confirmed')
    try:
        verify_container(c, view, image, user)
        report.update(configured=c['HostConfig']['Mounts'], resolved=c['Mounts'], container_state='owned')
        save()
        require(query('start', cid) == cid, 'Unconfirmed container start')
        body(cid)
    finally:
        report['container_state'] = 'removal unconfirmed'
        require(query('rm', '-f', cid) == cid and query('ps', '-aq', '--no-trunc', '--filter', 'id=' + cid) == '',
                'Removal of owned fixture container not confirmed')
        report['container_state'] = 'removed'
        save()


def local_peer(directory, *args):
    return subprocess.check_output([sys.executable, '-IB', str(PEER), *args], cwd=directory,
                                   text=True, timeout=10).strip()


def exchange(backing, guest, nonce, events):
    def host(*args):
        return local_peer(backing, *args)

    for who, writer, reader in [('guest', guest, host), ('host', host, guest)]:
        stem = f'pithos-{who}-{nonce}'
        for action, old, new in [('create', 'first\n', None), ('rename', None, 'first\n'),
                                 ('replace', None, 'replacement\n'), ('delete', None, None)]:
            require(json.loads(writer(action, stem)) == 'ok', f'{who} {action} not acknowledged')
            seen = json.loads(reader('observe', stem))
            events.append({'writer': who, 'operation': action, 'seen': seen})
            require(seen == {stem: old, stem + '.new': new, stem + '.tmp': None},
                    f'Peer did not see {who} {action}; stop without retrying')


def attempt(root, bundle, image, query, host, report, save, nonce):
    backing, view = root / 'backing', root / 'view'
    backing.mkdir(mode=0o700)
    view.mkdir(mode=0o700)
    marker, challenge = 'pithos-source-' + secrets.token_hex(12), secrets.token_hex(16)
    with (backing / marker).open('x', encoding='ascii') as stream:
        stream.write(challenge)
    proof = report['backing_check'] = {'name': marker, 'expected': hashlib.sha256(challenge.encode()).hexdigest()}

    def check_backing(side, response):
        observed = json.loads(response)
        proof[side] = hashlib.sha256(observed.encode()).hexdigest() if isinstance(observed, str) else None
        require(observed == challenge, f'{side} did not read the generated backing marker')

    require(not mount_rows(host, view), 'Unexpected mount at new fixture path')
    report['mount_state'] = 'mount unconfirmed'
    save()
    host('/sbin/mount', '-t', 'passthrough', str(backing), str(view))
    rows = mount_rows(host, view)
    require(len(rows) == 1, 'Cannot identify new scratch mount; inspect fixture')
    report.update(mount_record=rows[0], mount_state='mounted')
    try:
        save()
        check_backing('Mac view', local_peer(view, 'identify', marker))
        program = PEER.read_text()
        def body(cid):
            def guest(action, stem):
                return query('exec', cid, '/usr/bin/python3', '-IB', '-c', program, action, stem)
            check_backing('Guest view', guest('identify', marker))
            save()
            exchange(backing, guest, nonce, report['events'])
        use_container(query, view, image, f'{os.geteuid()}:{os.getegid()}', report, save, body)
    finally:
        if report['container_state'] in ('not requested', 'removed'):
            unmount(host, view, report)
        else:
            report['cleanup_warning'] = 'Container not settled; no unmount attempted'
        save()
    tag = 'pithos-guest-' + nonce
    predicate = f'subsystem == "{SUBSYSTEM}" AND category == "create" AND eventMessage == "{tag}"'
    records = json.loads(host('/usr/bin/log', 'show', '--last', '15m', '--style', 'json', '--predicate', predicate))
    report['witness'] = witness(records, bundle, tag)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--app', type=Path, help='reviewed, built Apple passthrough .app (not its source)')
    args = parser.parse_args(argv)
    report = dict(completed=False, container_state='not requested', mount_state='not requested', events=[])
    root = None
    def save():
        scratch = root / 'report.new'
        scratch.write_text(json.dumps(report, indent=2) + '\n')
        scratch.replace(root / 'report.json')
    def host(*cmd):
        return subprocess.check_output(cmd, stdin=subprocess.DEVNULL, cwd='/', text=True, timeout=30).strip()
    try:
        require(sys.platform == 'darwin' and os.geteuid() != 0, 'Run on the actual Mac as yourself, not inside Pi or with sudo')
        require(args.app and args.app.suffix == '.app', 'Supply --app with the reviewed sample build')
        app = args.app.expanduser().resolve(strict=True)
        bundles = [ext.resolve(strict=True) for folder in ('Extensions', 'PlugIns')
                   for ext in (app / 'Contents' / folder).glob('*.appex')]
        require(len(bundles) == 1 and app in bundles[0].parents, 'Expected one embedded sample extension')
        directory = PEER.parent
        require(directory.parent == Path.home().resolve() and directory.name.startswith('pithos-fskit-tools.')
                and directory.stat().st_mode & 0o777 == 0o700 and directory.stat().st_uid == os.geteuid(),
                'Copy and review the three tools in a fresh private ~/pithos-fskit-tools.* directory')
        sources = {n: hashlib.sha256((directory / n).read_bytes()).hexdigest()
                   for n in ('fskit_peer.py', 'fskit_transport.py', 'host_baseline.py')}
        require('DOCKER_CONTEXT' not in os.environ and 'DOCKER_HOST' not in os.environ,
                'Use the local Docker Desktop socket; unset DOCKER_CONTEXT and DOCKER_HOST for this probe')
        desktop = input('Docker Desktop version, VM and file-sharing backend shown in Settings (do not change them): ').strip()
        require(0 < len(desktop) <= 160, 'Missing Docker Desktop settings observation')
        root = Path(tempfile.mkdtemp(dir=Path.home(), prefix='pithos-fskit-run.')).resolve(strict=True)
        print(f'Scratch fixture and report retained at {root}', flush=True)
        report['sync_share_operator'] = require_virtual_share(input(
            'Check Docker Desktop → Resources → File sharing. If no synchronized share covers this fixture, '
            'type "no synchronized share" (otherwise press Return to stop): ').strip())
        config = root / 'empty-docker-config'
        config.mkdir(mode=0o700)
        conn = select_docker({'PATH': os.defpath, 'HOME': str(Path.home()), 'DOCKER_CONFIG': str(config)})
        def query(*cmd):
            conn.recheck()
            return conn.query(*cmd)
        require(query('info', '--format', '{{.OperatingSystem}}') == 'Docker Desktop', 'Expected Docker Desktop')
        image, = json.loads(query('image', 'inspect', IMAGE))
        require(image['Os'] == 'linux' and not image['Config'].get('Volumes')
                and re.fullmatch('sha256:[0-9a-f]{64}', image['Id']), 'Expected trusted cached Linux base without volumes')
        report.update(platform=platform.platform(), xcode=host('/usr/bin/xcodebuild', '-version'),
                      desktop_operator=desktop, daemon=conn.daemon, socket=str(conn.socket), image=image['Id'],
                      sample_extension=str(bundles[0]), source_sha256=sources)
        attempt(root, bundles[0], image['Id'], query, host, report, save, secrets.token_hex(12))
        report['completed'] = True
    except (OSError, EOFError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError, KeyboardInterrupt) as error:
        report['error'] = str(error) or type(error).__name__
        print('FSKit transport incomplete: ' + report['error'], file=sys.stderr)
    finally:
        if root is not None:
            save()
            print(f"Container: {report['container_state']}; mount: {report['mount_state']}. Report: {root / 'report.json'}")
    if report['completed']:
        print('Scratch transport observed. Restore the original extension setting. No Git isolation tested.')
    return 0 if report['completed'] else 1


if __name__ == '__main__':
    sys.exit(main())
