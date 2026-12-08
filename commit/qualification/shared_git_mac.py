"""Interactive Mac Docker Desktop qualification; only generated disposable worktrees."""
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


IMAGE = 'sha256:7432fc97139b94e35be4f5c3b75cc15424d251a446c7969edc2da7ff98c9da5d'
PI = '/opt/pi-npm/bin/pi'
ARGS = ['--offline', '--no-session', '--no-extensions', '--no-skills', '--no-themes',
        '--no-prompt-templates', '--no-context-files', '-e', '/probe/index.ts',
        '--skill', '/probe/skills/conventional-commit/SKILL.md']
LABEL = 'dev.pithos.shared-git'
SCRATCH = 'rw,nosuid,nodev,mode=1777'


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def verify_mounts(host, resolved, expected):
    require(not any(host.get(k) for k in ('Binds', 'VolumesFrom')) and host['Tmpfs'] == {'/tmp': SCRATCH},
            'Unexpected secondary mount configuration')
    configured = host['Mounts']
    # --tmpfs is recorded separately in HostConfig; some engines also list it as effective.
    scratch = [m for m in resolved if m['Type'] == 'tmpfs']
    require(not scratch or (len(scratch) == 1 and scratch[0]['Destination'] == '/tmp'
                            and scratch[0]['RW'] is True and not scratch[0].get('Source')), 'Unexpected tmpfs')
    binds = [m for m in resolved if m['Type'] != 'tmpfs']
    require(len(configured) == len(binds) == len(expected), 'Unexpected mount count')
    for src, dst, ro in expected:
        sources = (src, '/host_mnt' + src)
        require(any(set(m) <= {'Type', 'Source', 'Target', 'ReadOnly'} and m['Type'] == 'bind'
                    and m['Source'] in sources and m['Target'] == dst and m.get('ReadOnly', False) is ro
                    for m in configured), 'Unexpected configured bind: ' + dst)
        require(any(m['Type'] == 'bind' and m['Source'] in sources and m['Destination'] == dst
                    and m['RW'] is (not ro) and m['Propagation'] == 'rprivate' for m in binds),
                'Unexpected effective bind: ' + dst)


def checked(query, daemon, *args, **kwargs):
    def confirm():
        require(query('info', '--format', '{{.ID}}') == daemon, 'Original daemon not confirmed')
    confirm()
    try:
        return query(*args, **kwargs)
    finally:
        confirm()


def created_id(receipt, raw):
    cid = receipt.read_bytes()
    require(re.fullmatch(rb'[0-9a-f]{64}', cid) and raw == cid+b'\n', 'Unconfirmed full container ID')
    return cid.decode('ascii')


class Containers:
    def __init__(self, query, root, validate, common, report, save):
        self.query, self.root, self.validate, self.common = query, root, validate, common
        self.report, self.save = report, save
        self.user = f'{os.getuid()}:{os.getgid()}'
        self.objects = {}

    def phase(self, message):
        self.report['phase'] = message
        self.report.setdefault('history', []).append(message)
        self.save()

    def create(self, role, repo):
        self.validate()
        path = str(repo.path)
        mounts = [(path, path, False), (str(self.root/'bundle'), '/probe', True)]
        if role == 'linked':
            mounts.append((str(self.common), str(self.common), False))
        options = []
        for src, dst, ro in mounts:
            require(not any(c in src+dst for c in ',"\r\n'), 'Unsupported bind path')
            options.extend(['--mount', f'type=bind,src={src},dst={dst}' + (',readonly' if ro else '')])
        receipt = self.root / (role+'.cid')
        claim = self.report['claim'] + '-' + role
        self.phase('create requested: '+role)
        raw = self.query('create', '-it', '--cidfile', str(receipt), '--pull=never', '--network=none', '--restart=no',
                         '--read-only', '--cap-drop=ALL', '--security-opt=no-new-privileges', '--user='+self.user,
                         '--no-healthcheck', '--log-driver=none', '--tmpfs', '/tmp:'+SCRATCH, '--env=HOME=/tmp',
                         '--label', LABEL+'='+claim, '--workdir', path, *options, '--entrypoint='+PI, IMAGE, *ARGS)
        cid = created_id(receipt, raw)
        require(cid not in self.objects, 'Duplicate ID')
        self.objects[cid] = (claim, path, mounts)
        self.report.setdefault('containers', {})[role] = cid
        self.inspect(cid, 'created')
        return cid

    def inspect(self, cid, status):
        claim, path, mounts = self.objects[cid]
        obj, = json.loads(self.query('container', 'inspect', cid))
        c, h, s = obj['Config'], obj['HostConfig'], obj['State']
        require(obj['Id'] == cid and obj['Image'] == IMAGE and c['Labels'].get(LABEL) == claim
                and c['User'] == self.user and c['WorkingDir'] == path and c['Entrypoint'] == [PI] and c['Cmd'] == ARGS
                and c['OpenStdin'] is True and c['Tty'] is True and not c.get('Volumes')
                and [v for v in c['Env'] if v.startswith('HOME=')] == ['HOME=/tmp']
                and h['NetworkMode'] == 'none' and h['ReadonlyRootfs'] is True and h['AutoRemove'] is False
                and h['RestartPolicy']['Name'] == 'no' and h['Privileged'] is False and h['CapDrop'] == ['ALL']
                and h['SecurityOpt'] in (['no-new-privileges'], ['no-new-privileges:true'])
                and not any(h.get(k) for k in ('CapAdd', 'Devices', 'DeviceRequests'))
                and obj['RestartCount'] == 0 and s['Status'] == status and not s['OOMKilled'] and not s['Error'],
                'Unexpected identity, isolation or state for '+cid)
        verify_mounts(h, obj['Mounts'], mounts)
        self.report.setdefault('observations', []).append(dict(id=cid, status=status, started=s['StartedAt'],
                    exit=s['ExitCode'], configured=h['Mounts'], tmpfs=h['Tmpfs'], resolved=obj['Mounts']))
        self.save()
        return s

    def start(self, cid, previous, attached):
        self.inspect(cid, previous)
        self.validate()
        self.phase('start requested: '+cid)
        if attached:
            self.query('start', '-ai', cid, interactive=True)
            require(self.inspect(cid, 'exited')['ExitCode'] == 0, 'Linked Pi did not exit cleanly')
        else:
            require(self.query('start', cid) == cid.encode()+b'\n', 'Unconfirmed detached start')

    def stop(self, cid):
        self.inspect(cid, 'running')
        self.phase('stop requested: '+cid)
        require(self.query('stop', cid) == cid.encode()+b'\n', 'Unconfirmed stop')

    def remove(self, cid):
        self.inspect(cid, 'exited')
        self.phase('remove requested: '+cid)
        require(self.query('rm', cid) == cid.encode()+b'\n', 'Unconfirmed removal')
        require(self.query('container', 'ls', '-aq', '--no-trunc', '--filter', 'id='+cid) == b'', 'ID still listed')
        self.phase('removed: '+cid)


def wait_primary(repo, timeout=30):
    marker = repo.path / '.fixture-primary-ready'
    end = time.monotonic() + timeout
    while not marker.exists() and time.monotonic() < end:
        time.sleep(0.1)
    require(marker.is_file() and not marker.is_symlink() and marker.stat().st_nlink == 1
            and marker.stat().st_size == 17 and marker.read_bytes() == b'Pi session ready\n',
            'Primary Pi did not report session_start')


def sessions(run, fixture, primary, linked, report, save):
    before = report['before'] = fixture.state(primary, linked)
    require(before['receipt'] is None, 'Unexpected existing result')
    p = run.create('primary', primary)
    l = run.create('linked', linked)
    run.start(p, 'created', False)
    wait_primary(primary)
    report['primary_pi_session_ready'] = True
    started = run.inspect(p, 'running')['StartedAt']
    for action, previous, verify in [('decline', 'created', fixture.check_decline), ('approve', 'exited', fixture.check_approve)]:
        require(run.inspect(p, 'running')['StartedAt'] == started, 'Primary restarted')
        run.phase('awaiting human '+action)
        print(f'Linked Pi: type /commit, then {action.upper()} the existing confirmation dialog for '
              '"test: commit linked fixture hunk". Do not approve any other proposal. '
              'After the result, exit with Ctrl+D on empty input.', flush=True)
        run.start(l, previous, True)
        require(run.inspect(p, 'running')['StartedAt'] == started, 'Primary restarted during session')
        after = report[action] = fixture.state(primary, linked)
        save()
        verify(before, after)
        run.phase(action+' verified')
    run.stop(p)
    run.remove(l)
    run.remove(p)


def identity(path):
    s = path.stat()
    return s.st_dev, s.st_ino


def main():
    require(sys.platform == 'darwin' and os.getuid() != 0 and sys.flags.isolated and len(sys.argv) == 1,
            'Run with python3 -I on the Mac as yourself, without arguments')
    require(all(os.isatty(fd) for fd in (0, 1, 2)), 'Use a real interactive terminal')
    require(not any(k in os.environ for k in ('DOCKER_CONTEXT', 'DOCKER_HOST')), 'Unset Docker host/context overrides')
    home = Path.home().resolve(strict=True)
    tools = Path(__file__).resolve(strict=True).parent
    require(tools.parent == home and tools.name.startswith('pithos-shared-tools.') and tools.stat().st_uid == os.getuid()
            and stat.S_IMODE(tools.stat().st_mode) == 0o700, 'Use reviewed owner-private ~/pithos-shared-tools.*')
    for name in ('shared_git_fixture.py', 'host_registration.py', 'host_baseline.py', 'shared_git_mac.py'):
        source = tools / name
        require(source.resolve(strict=True) == source and source.is_file() and source.stat().st_uid == os.getuid()
                and source.stat().st_nlink == 1, 'Expected reviewed private file: '+name)
    os.umask(0o077)
    os.environ['PATH'] = '/usr/bin:/bin:/usr/sbin:/sbin'
    sys.path.insert(0, str(tools))
    import shared_git_fixture as fixture
    from host_registration import host_selection

    root = Path(tempfile.mkdtemp(prefix='pithos-shared-run.', dir=home))
    print('Retained fixture and report:', root, flush=True)
    report = dict(result='incomplete', claim=secrets.token_hex(16), image=IMAGE, phase='setup')

    def save():
        tmp = root/'report.new'
        tmp.write_text(json.dumps(report, indent=2)+'\n')
        tmp.replace(root/'report.json')

    save()
    try:
        config = root/'private-cli'
        config.mkdir()
        cli = Path('/Applications/Docker.app/Contents/Resources/bin/docker')
        socket = home/'.docker/run/docker.sock'
        require(stat.S_ISSOCK(socket.stat().st_mode), 'Expected Docker Desktop socket')
        pins = identity(cli), identity(socket)
        env = dict(PATH=os.environ['PATH'], HOME=str(home), DOCKER_CONFIG=str(config), TERM=os.environ.get('TERM', 'xterm'))

        def query(*args, interactive=False):
            def pin():
                require((identity(cli), identity(socket)) == pins, 'Docker CLI/socket changed')
            pin()
            try:
                cmd = [str(cli), '--host', 'unix://'+str(socket), *args]
                if interactive:
                    subprocess.run(cmd, check=True, env=env, cwd='/')
                    return None
                return subprocess.check_output(cmd, stdin=subprocess.DEVNULL, env=env, cwd='/', timeout=60)
            finally:
                pin()

        daemon = query('info', '--format', '{{.ID}}')
        require(re.fullmatch(rb'[A-Za-z0-9:-]+\n', daemon), 'Unexpected daemon ID')
        report['daemon'] = daemon.decode().strip()

        def docker(*args, **kwargs):
            return checked(query, daemon, *args, **kwargs)

        require(docker('info', '--format', '{{.OperatingSystem}}') == b'Docker Desktop\n', 'Not Docker Desktop')
        image, = json.loads(docker('image', 'inspect', IMAGE))
        require(image['Id'] == IMAGE and image['Os'] == 'linux' and not image['Config'].get('Volumes'),
                'Expected exact local image without image-defined volumes')
        repos = root/'repos'
        repos.mkdir()
        primary, linked = fixture.make_fixture(repos)
        common = primary.path/'.git'
        require(primary.path.parent == linked.path.parent == repos and primary.git_dir == primary.common_dir == common
                and linked.common_dir == common, 'Unexpected fixture checkout layout')
        fixture.make_bundle(tools/'extension', tools/'fixture_ui.ts', root/'bundle', primary, linked)
        report['sources'] = {name: hashlib.sha256((tools/name).read_bytes()).hexdigest() for name in (
            'shared_git_mac.py', 'shared_git_fixture.py', 'host_registration.py', 'host_baseline.py', 'fixture_ui.ts',
            'extension/src/commit.ts', 'extension/src/plan-state.ts', 'extension/skills/conventional-commit/SKILL.md',
            'extension/LICENSE', 'extension/NOTICE.md')}
        require(not (primary.path / '.fixture-primary-ready').exists(), 'Unexpected ready marker')
        with host_selection(linked.path, common) as selected:
            pinned = {p: identity(p) for p in (primary.path, linked.path, common, linked.git_dir, root/'bundle')}

            def validate():
                require(selected.verify() == linked.git_dir and all(p.resolve(strict=True) == p and identity(p) == i
                        for p, i in pinned.items()), 'Generated fixture or registration changed')

            validate()
            sessions(Containers(docker, root, validate, common, report, save), fixture, primary, linked, report, save)
        report.update(result='passed', phase='complete')
        save()
    except (Exception, KeyboardInterrupt) as exc:
        report['error'] = str(exc) or type(exc).__name__
        save()
        raise


if __name__ == '__main__':
    try:
        main()
    except (Exception, KeyboardInterrupt) as exc:
        sys.exit(f'Incomplete; retain fixture and inspect manually, do not retry: {exc}')
