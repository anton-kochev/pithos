"""Fixed scratch-file operations, run in the generated backing dir or guest workdir."""
import json
import os
from pathlib import Path
import re
import stat
import sys


def read_scratch(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, 'rb') as f:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > 64:
            raise ValueError('unexpected scratch file type or size')
        return f.read(65).decode('ascii')


def run(action, stem):
    if action == 'identify' and re.fullmatch(r'pithos-source-[0-9a-f]{24}', stem):
        return read_scratch(Path(stem))
    if not re.fullmatch(r'pithos-(host|guest)-[0-9a-f]{24}', stem):
        raise ValueError('not a fixture filename')
    old, new, tmp = (Path(stem + suffix) for suffix in ('', '.new', '.tmp'))
    if action == 'observe':
        return {path.name: read_scratch(path) for path in (old, new, tmp)}
    if action == 'create':
        with old.open('xb') as f:
            f.write(b'first\n')
    elif action == 'rename':
        old.rename(new)
    elif action == 'replace':
        with tmp.open('xb') as f:
            f.write(b'replacement\n')
        tmp.replace(new)
    elif action == 'delete':
        new.unlink()
    else:
        raise ValueError('not a fixture operation')
    return 'ok'


if __name__ == '__main__':
    print(json.dumps(run(*sys.argv[1:])))
