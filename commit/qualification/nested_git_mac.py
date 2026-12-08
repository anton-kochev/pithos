"""Qualify the direct nested .git bind on Docker Desktop using dummy files only.

No Git commands, Pi sessions, real checkouts, credentials or external network.
"""
import errno
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import sys
import tempfile
import time

LABEL = 'dev.pithos.nested-git-probe'
PYTHON = '/usr/bin/python3'
HELPER_SHA256 = 'c9336c625b6a03d6ac49e52f9f9431c41e0e43f7036cf9cbc1d9194f8bb66287'
# The only guest operations are on files in this generated fixture.
GUEST = '''import errno, pathlib, sys, time
role, tag, common = sys.argv[1:]
common = pathlib.Path(common)
def require(ok, message):
    if not ok:
        raise RuntimeError(message)
def publish(name, value):
    tmp = common / (name + '.tmp')
    tmp.write_text(value)
    tmp.replace(common / name)
if role == 'primary':
    require(pathlib.Path.cwd() / '.git' == common, 'Unexpected primary directory')
    try:
        common.rename(common.with_name('.probe-relocated'))
    except OSError as error:
        require(error.errno == errno.EBUSY, (error.errno, str(error)))
    else:
        raise RuntimeError('Nested mount did not protect its location')
    publish('primary-marker', tag + ':pinned')
    end = time.monotonic() + 120
    while not (common / 'linked-marker').exists():
        require(time.monotonic() < end, 'Linked witness timed out')
        time.sleep(0.05)
    require((common / 'linked-marker').read_text() == tag + ':linked', 'Wrong linked marker')
else:
    require(role == 'linked', 'Unexpected role')
    require(not (common.parent / 'ordinary-file').exists(), 'Primary working file visible')
    require((common / 'primary-marker').read_text() == tag + ':pinned', 'Wrong primary marker')
    (pathlib.Path.cwd() / 'linked-file').write_text(tag)
    publish('linked-marker', tag + ':linked')
'''


def require(ok, text):
    if not ok:
        raise RuntimeError(text)


def attempt(query, root, tag, report, save, helpers, *, timeout=20):
    # The caller owns a new private root. No path is supplied by a checkout.
    primary, linked = root / 'primary', root / 'linked'
    primary.mkdir()
    linked.mkdir()
    common = primary / '.git'
    common.mkdir()
    (primary / 'ordinary-file').write_text('primary only')
    pinned = {p: helpers.identity(p) for p in (primary, linked, common)}
    user = f'{os.getuid()}:{os.getgid()}'
    objects = {}

    def phase(name):
        report['phase'] = name
        save()

    def validate():
        require(all(p.resolve(strict=True) == p and helpers.identity(p) == ident
                    for p, ident in pinned.items()), 'Generated directory identity changed')
        require((primary / 'ordinary-file').read_text() == 'primary only', 'Primary working file changed')

    def inspect(cid, status):
        role, workspace, mounts, argv = objects[cid]
        obj, = json.loads(query('container', 'inspect', cid))
        c, h, s = obj['Config'], obj['HostConfig'], obj['State']
        require(obj['Id'] == cid and obj['Image'] == helpers.IMAGE and c['Labels'].get(LABEL) == tag + ':' + role
                and c['User'] == user and c['WorkingDir'] == str(workspace) and c['Entrypoint'] == [PYTHON]
                and c['Cmd'] == argv and not c.get('Volumes') and h['NetworkMode'] == 'none'
                and h['ReadonlyRootfs'] is True and h['AutoRemove'] is False and h['RestartPolicy']['Name'] == 'no'
                and h['Privileged'] is False and h['CapDrop'] == ['ALL'] and not any(h.get(k) for k in ('CapAdd', 'Devices', 'DeviceRequests'))
                and h['SecurityOpt'] in (['no-new-privileges'], ['no-new-privileges:true']) and obj['RestartCount'] == 0
                and s['Status'] == status and not s['OOMKilled'] and not s['Error'], 'Unexpected container identity or state')
        helpers.verify_mounts(h, obj['Mounts'], mounts)
        report.setdefault('observations', []).append(dict(id=cid, status=status, started=s['StartedAt'], exit=s['ExitCode'],
                                                          configured=h['Mounts'], resolved=obj['Mounts']))
        save()
        return s

    def create(role, workspace):
        validate()
        mounts = [(str(workspace), str(workspace), False), (str(common), str(common), False)]
        options = []
        for src, dst, _ in mounts:
            require(not any(ch in src + dst for ch in ',"\r\n'), 'Unsupported fixture path')
            options.extend(['--mount', f'type=bind,src={src},dst={dst}'])
        receipt = root / (role + '.cid')
        argv = ['-I', '-c', GUEST, role, tag, str(common)]
        phase('create requested: ' + role)
        raw = query('create', '--cidfile', str(receipt), '--pull=never', '--network=none', '--restart=no',
                    '--read-only', '--cap-drop=ALL', '--security-opt=no-new-privileges', '--user=' + user,
                    '--no-healthcheck', '--log-driver=none', '--tmpfs', '/tmp:' + helpers.SCRATCH,
                    '--label', LABEL + '=' + tag + ':' + role, '--workdir', str(workspace), *options,
                    '--entrypoint=' + PYTHON, helpers.IMAGE, *argv)
        cid = helpers.created_id(receipt, raw)
        require(cid not in objects, 'Duplicate container ID')
        objects[cid] = (role, workspace, mounts, argv)
        report.setdefault('containers', {})[role] = cid
        inspect(cid, 'created')
        return cid

    p = create('primary', primary)
    phase('primary start requested')
    require(query('start', p) == p.encode() + b'\n', 'Unknown primary start outcome')
    marker = common / 'primary-marker'
    end = time.monotonic() + timeout
    while not marker.exists() and time.monotonic() < end:
        time.sleep(0.05)
    require(marker.is_file() and not marker.is_symlink() and marker.read_text() == tag + ':pinned',
            'Primary did not observe the nested mount protection')
    validate()
    started = inspect(p, 'running')['StartedAt']
    l = create('linked', linked)
    require(inspect(p, 'running')['StartedAt'] == started, 'Primary restarted before linked start')
    phase('linked start requested')
    query('start', '--attach', l)
    require(inspect(l, 'exited')['ExitCode'] == 0, 'Linked did not observe shared writes')
    # Both guests finish normally after the shared marker exchange.
    phase('waiting for primary exit')
    end = time.monotonic() + timeout
    code = query('container', 'wait', p)
    require(code == b'0\n' and time.monotonic() <= end, 'Primary exit was not confirmed')
    s = inspect(p, 'exited')
    require(s['StartedAt'] == started and s['ExitCode'] == 0, 'Primary observer changed or failed')
    validate()
    require((common / 'linked-marker').read_text() == tag + ':linked' and (linked / 'linked-file').read_text() == tag,
            'Missing host-visible shared or linked file write')
    report['observed'] = dict(primary_rename_errno=errno.EBUSY, shared_markers=True, linked_write=True,
                              primary_working_file_unchanged=True, original_directory_identities=True)
    for cid in (l, p):
        inspect(cid, 'exited')
        phase('remove requested: ' + cid)
        require(query('rm', cid) == cid.encode() + b'\n', 'Unknown removal outcome')
        require(query('container', 'ls', '--all', '--no-trunc', '--filter', 'id=' + cid, '--format', '{{.ID}}') == b'',
                'Container still listed')
        report.setdefault('removed', []).append(cid)
        save()
    report.update(result='passed', phase='complete')
    save()


def main():
    require(sys.platform == 'darwin' and os.geteuid() != 0 and sys.flags.isolated and len(sys.argv) == 1,
            'Run with python3 -I on the Mac as yourself, without arguments')
    require(not any(k in os.environ for k in ('DOCKER_CONTEXT', 'DOCKER_HOST')), 'Unset Docker host/context overrides')
    home = Path.home().resolve(strict=True)
    tools = Path(__file__).resolve(strict=True).parent
    require(tools.parent == home and tools.name.startswith('pithos-nested-tools.')
            and tools.stat().st_uid == os.getuid() and stat.S_IMODE(tools.stat().st_mode) == 0o700,
            'Use reviewed owner-private ~/pithos-nested-tools.*')
    names = ['nested_git_mac.py', 'shared_git_mac.py']
    require({p.name for p in tools.iterdir()} == set(names), 'Expected only the two reviewed files in tools')
    for name in names:
        source = tools / name
        require(source.resolve(strict=True) == source and source.is_file() and source.stat().st_uid == os.getuid()
                and source.stat().st_nlink == 1 and source.stat().st_mode & 0o022 == 0,
                'Expected reviewed private file: ' + name)
    sources = {n: hashlib.sha256((tools / n).read_bytes()).hexdigest() for n in names}
    require(sources['shared_git_mac.py'] == HELPER_SHA256, 'Reviewed helper checksum differs')
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(tools))
    import shared_git_mac as helpers
    os.umask(0o077)
    root = Path(tempfile.mkdtemp(prefix='pithos-nested-run.', dir=home))
    print('Retained fixture and report:', root, flush=True)
    report = dict(result='incomplete', claim=secrets.token_hex(16), image=helpers.IMAGE, phase='setup',
                  sources=sources)
    def save():
        temp = root / 'report.new'
        temp.write_text(json.dumps(report, indent=2) + '\n')
        temp.replace(root / 'report.json')
    save()
    try:
        config = root / 'private-cli'
        config.mkdir()
        cli = Path('/Applications/Docker.app/Contents/Resources/bin/docker').resolve(strict=True)
        socket = home / '.docker/run/docker.sock'
        require(stat.S_ISSOCK(socket.stat().st_mode), 'Expected local Docker Desktop socket')
        pins = helpers.identity(cli), helpers.identity(socket)
        env = dict(PATH='/usr/bin:/bin:/usr/sbin:/sbin', HOME=str(home), DOCKER_CONFIG=str(config))
        def query(*args):
            require((helpers.identity(cli), helpers.identity(socket)) == pins, 'Docker CLI or socket changed')
            try:
                return subprocess.check_output([str(cli), '--host', 'unix://' + str(socket), *args], env=env,
                                               stdin=subprocess.DEVNULL, cwd='/', timeout=60)
            finally:
                require((helpers.identity(cli), helpers.identity(socket)) == pins, 'Docker CLI or socket changed')
        daemon = query('info', '--format', '{{.ID}}')
        require(re.fullmatch(rb'[A-Za-z0-9:-]+\n', daemon), 'Unexpected daemon ID')
        report['daemon'] = daemon.decode().strip()
        def checked(*args):
            return helpers.checked(query, daemon, *args)
        require(checked('info', '--format', '{{.OperatingSystem}}') == b'Docker Desktop\n', 'Not Docker Desktop')
        image, = json.loads(checked('image', 'inspect', helpers.IMAGE))
        require(image['Id'] == helpers.IMAGE and image['Os'] == 'linux' and not image['Config'].get('Volumes'),
                'Expected exact cached base image without image-defined volumes')
        attempt(checked, root, report['claim'], report, save, helpers)
    except (Exception, KeyboardInterrupt) as exc:
        report.update(result='incomplete', error=str(exc) or type(exc).__name__)
        save()
        raise
    print('Nested bind location protected; shared writes reached host; both exact IDs removed.')


if __name__ == '__main__':
    try:
        main()
    except (Exception, KeyboardInterrupt) as exc:
        sys.exit(f'Incomplete; retain fixture and inspect manually, do not retry: {exc}')
