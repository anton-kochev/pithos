"""Mac-only Docker consumer lifetime check. No bind mounts or Git operations."""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import secrets
import stat
import subprocess
import sys
import tempfile


# Previously identified local Pithos base. A different image needs separate review.
IMAGE = 'sha256:7432fc97139b94e35be4f5c3b75cc15424d251a446c7969edc2da7ff98c9da5d'
LABEL = 'dev.pithos.qualification'


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def attempt(query, root, tag, daemon, report, save):
    def checked(*args):
        expected = (daemon + '\n').encode()
        require(query('info', '--format', '{{.ID}}') == expected, 'Original daemon not confirmed')
        output = query(*args)
        require(query('info', '--format', '{{.ID}}') == expected, 'Daemon changed during observation')
        return output

    def phase(name):
        report['phase'] = name
        save()

    report['listings'] = []
    phase('create requested; retain on uncertainty')
    receipt = root / 'cid'
    raw = checked('create', '--cidfile', str(receipt), '--pull=never', '--network=none', '--restart=no',
                  '--read-only', '--cap-drop=ALL', '--security-opt=no-new-privileges', '--user=65534:65534',
                  '--no-healthcheck', '--log-driver=none', '--label', LABEL + '=' + tag,
                  '--entrypoint=/bin/echo', IMAGE, tag)
    cid = receipt.read_bytes()
    require(re.fullmatch(b'[0-9a-f]{64}', cid) and raw == cid + b'\n', 'Create response and private receipt differ')
    target = cid.decode('ascii')
    report['container'] = target

    def inspect(state):
        obj, = json.loads(checked('container', 'inspect', target))
        c, h, s = obj['Config'], obj['HostConfig'], obj['State']
        require(obj['Id'] == target and obj['Image'] == IMAGE and obj['Mounts'] == []
                and c['Labels'].get(LABEL) == tag and c['Entrypoint'] == ['/bin/echo'] and c['Cmd'] == [tag]
                and h['NetworkMode'] == 'none' and h['ReadonlyRootfs'] is True and h['AutoRemove'] is False
                and h['RestartPolicy']['Name'] == 'no' and s['Status'] == state and s['ExitCode'] == 0,
                'Unexpected container identity, configuration or state')
        report.setdefault('inspections', []).append(dict(id=obj['Id'], status=s['Status'], exit=s['ExitCode'], mounts=obj['Mounts']))

    def list_id(expect):
        raw = checked('container', 'ls', '--all', '--no-trunc', '--filter', 'id=' + target, '--format', '{{.ID}}')
        report['listings'].append(raw.decode('ascii'))
        require(raw == expect, 'Unexpected full-ID listing')

    inspect('created')
    for number in (1, 2):
        phase(f'start {number} requested')
        require(checked('start', '--attach', target) == (tag + '\n').encode(), 'Missing exact process output')
        inspect('exited')
        list_id(cid + b'\n')
    phase('remove requested; no retry on uncertain outcome')
    require(checked('rm', target) == cid + b'\n', 'Missing exact removal receipt')
    list_id(b'')
    report.update(result='removed', phase='complete')
    save()


def main():
    require(sys.platform == 'darwin' and os.geteuid() != 0 and sys.flags.isolated,
            'Run with python3 -I on the Mac, as yourself')
    require(not any(k in os.environ for k in ('DOCKER_CONTEXT', 'DOCKER_HOST')), 'Unset Docker context/host overrides')
    source = Path(__file__).resolve(strict=True)
    home = Path.home().resolve(strict=True)
    folder = source.parent
    require(folder.parent == home and folder.name.startswith('pithos-lifetime-tools.')
            and folder.stat().st_uid == os.getuid() and stat.S_IMODE(folder.stat().st_mode) == 0o700,
            'Use a reviewed copy in a fresh private ~/pithos-lifetime-tools.* directory')
    cli = Path('/Applications/Docker.app/Contents/Resources/bin/docker').resolve(strict=True)
    socket_path = home / '.docker/run/docker.sock'
    def identity(p):
        s = p.stat()
        return (s.st_dev, s.st_ino)
    require(stat.S_ISSOCK(socket_path.stat().st_mode), 'Expected local Docker Desktop socket')
    pins = (identity(cli), identity(socket_path))
    os.umask(0o077)
    root = Path(tempfile.mkdtemp(dir=home, prefix='pithos-lifetime-run.'))
    print(f'Fixture and report: {root}', flush=True)
    config = root / 'empty-docker-config'
    config.mkdir()
    env = dict(PATH=os.defpath, HOME=str(home), DOCKER_CONFIG=str(config))
    def query(*args):
        def recheck():
            require((identity(cli), identity(socket_path)) == pins, 'Docker CLI or socket changed')
        recheck()
        out = subprocess.check_output([str(cli), '--host', 'unix://' + str(socket_path), *args], env=env,
                                      stdin=subprocess.DEVNULL, cwd='/', timeout=45)
        recheck()
        return out
    tag = secrets.token_hex(16)
    report = dict(result='incomplete', claim=tag, image=IMAGE, platform=platform.platform(), socket=str(socket_path),
                  source_sha256=hashlib.sha256(source.read_bytes()).hexdigest())
    def save():
        tmp = root / 'report.new'
        tmp.write_text(json.dumps(report, indent=2) + '\n')
        tmp.replace(root / 'report.json')
    try:
        require(query('info', '--format', '{{.OperatingSystem}}') == b'Docker Desktop\n', 'Not Docker Desktop')
        daemon = query('info', '--format', '{{.ID}}')
        require(re.fullmatch(rb'[A-Za-z0-9:-]+\n', daemon), 'Unexpected Docker daemon ID')
        report['daemon'] = daemon[:-1].decode('ascii')
        image, = json.loads(query('image', 'inspect', IMAGE))
        require(image['Id'] == IMAGE and image['Os'] == 'linux' and not image['Config'].get('Volumes'),
                'Expected exact cached base image without image-defined volumes')
        attempt(query, root, tag, report['daemon'], report, save)
    except (Exception, KeyboardInterrupt) as error:
        report['error'] = str(error) or type(error).__name__
        save()
        raise
    print('Observed: same exited container restarted, then exact ID removed on original daemon.')


if __name__ == '__main__':
    try:
        main()
    except (Exception, KeyboardInterrupt) as exc:
        sys.exit(f'Incomplete; do not retry or clean up uncertain state: {exc}')
