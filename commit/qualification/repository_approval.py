"""WT-03 host permission probes. Only use with generated, settled local fixtures.

The host supplies a private registry outside every bind, never a project setting.
identify() returns an observation, not a capability to mount, stage or commit.
"""
from contextlib import ExitStack, contextmanager
import fcntl
import hashlib
import json
import os
import re
from pathlib import Path
import secrets
import stat
import subprocess
import sys

import host_registration as reg
from host_registration import Refused


class UpdateUncertain(RuntimeError):
    """The registry update could not be confirmed durable. Reconcile on the host."""


def disjoint(a, b):
    if a == b or a in b.parents or b in a.parents:
        raise Refused('repository approval store overlaps the checkout')


def trusted_directory(stack, path, *, private=False):
    if path.anchor != '/' or '..' in path.parts or path == Path('/'):
        raise Refused('expected a canonical host directory')
    uid = os.geteuid()
    fd = reg.open_at(stack, '/', reg.DIRECTORY)
    for i, part in enumerate(path.parts[1:], 2):
        fd = reg.open_at(stack, part, reg.DIRECTORY, fd)
        info = os.fstat(fd)
        last = i == len(path.parts)
        sticky_parent = not last and info.st_uid == 0 and info.st_mode & stat.S_ISVTX
        if (info.st_uid not in (0, uid) or (info.st_mode & 0o022 and not sticky_parent)
                or (last and (info.st_uid != uid or (private and stat.S_IMODE(info.st_mode) != 0o700)))):
            raise Refused('unsafe host directory ownership or mode')
    return fd


@contextmanager
def registry(store, *, writing=False):
    with ExitStack() as stack:
        try:
            fd = trusted_directory(stack, store, private=True)
            fcntl.flock(fd, (fcntl.LOCK_EX if writing else fcntl.LOCK_SH) | fcntl.LOCK_NB)
            yield fd
        except OSError as error:
            raise Refused(f'repository approval unavailable: {error}') from error


def key(primary):
    return hashlib.sha256(os.fsencode(primary)).hexdigest()


def document(primary, common_fd, primary_fd, *, shared_git=False):
    fields = {'version': 1, 'primary': str(primary), 'root_id': identity(primary_fd), 'git_id': identity(common_fd)}
    if shared_git:
        fields.update(version=2, permission='pi-shared-git-rw')
    return json.dumps(fields, sort_keys=True).encode()


def identity(fd):
    info = os.fstat(fd)
    if sys.platform == 'darwin' and getattr(info, 'st_birthtime', 0) > 0:
        birth = info.st_birthtime.hex()
    elif sys.platform == 'linux':
        # Python's Linux stat_result lacks birth time. Query the pinned descriptor
        # with the fixture host's system stat, never a repository-provided path.
        try:
            result = subprocess.run(['/usr/bin/stat', '-L', '--printf=%w', f'/proc/self/fd/{fd}'],
                                    cwd='/', env={'LC_ALL': 'C', 'TZ': 'UTC0'}, pass_fds=(fd,),
                                    stdin=subprocess.DEVNULL, capture_output=True, timeout=2)
        except (OSError, subprocess.TimeoutExpired) as error:
            raise Refused('cannot verify directory birth time') from error
        if result.returncode or not re.fullmatch(rb'\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{9} \+0000', result.stdout):
            raise Refused('directory birth time unavailable')
        birth = result.stdout.decode('ascii')
    else:
        raise Refused('directory birth time unavailable')
    return [info.st_dev, info.st_ino, birth]


def check_common(common):
    info = os.fstat(common)
    if info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise Refused('unsafe common Git directory')
    for name in ('gitdir', 'commondir'):
        try:
            os.stat(name, dir_fd=common, follow_symlinks=False)
        except FileNotFoundError:
            continue
        raise Refused('expected a primary checkout with a direct .git directory')
    with ExitStack() as stack:
        reg.open_at(stack, 'objects', reg.DIRECTORY, common)
        reg.open_at(stack, 'refs', reg.DIRECTORY, common)
        reg.record(common, 'HEAD')


def read_grant(store_fd, name):
    try:
        info = os.stat(name, dir_fd=store_fd, follow_symlinks=False)
    except FileNotFoundError:
        raise Refused('repository not approved') from None
    if not stat.S_ISREG(info.st_mode):
        raise Refused('unsafe approval file')
    with ExitStack() as stack:
        fd = reg.open_at(stack, name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, store_fd)
        opened = os.fstat(fd)
        if (not os.path.samestat(info, opened) or opened.st_uid != os.geteuid() or opened.st_nlink != 1
                or stat.S_IMODE(opened.st_mode) != 0o600 or opened.st_size > reg.MAX_RECORD):
            raise Refused('unsafe approval file')
        data = os.read(fd, reg.MAX_RECORD + 1)
        if len(data) != opened.st_size:
            raise Refused('incomplete approval file')
        return data


def remember(store, primary):
    """Explicit private-preparation approval. It never grants writable Git access."""
    _remember(store, primary, shared_git=False)


def remember_shared_git(store, primary):
    """Separate explicit host grant in a separate fixture store. No implicit upgrade."""
    _remember(store, primary, shared_git=True)


def _remember(store, primary, *, shared_git):
    disjoint(store, primary)
    with registry(store, writing=True) as db, ExitStack() as stack:
        root = trusted_directory(stack, primary)
        common = reg.open_at(stack, '.git', reg.DIRECTORY, root)
        check_common(common)
        data = document(primary, common, root, shared_git=shared_git)
        if len(data) > reg.MAX_RECORD:
            raise Refused('approval record too long')
        name = key(primary)
        names = set(grant_names(db))
        if name in names:
            if read_grant(db, name) != data:
                raise Refused('stored repository changed; forget it before enrolling again')
            return
        if len(names) >= MAX_APPROVALS:
            raise Refused('approval store full')
        scratch = '.new-' + secrets.token_hex(16)
        fd = os.open(scratch, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=db)
        published = False
        try:
            with os.fdopen(fd, 'wb') as out:
                os.fchmod(fd, 0o600)  # Only the new private file, never an existing record.
                out.write(data)
                out.flush()
                os.fsync(fd)
                os.rename(scratch, name, src_dir_fd=db, dst_dir_fd=db)
                published = True
                try:
                    os.fsync(db)
                except OSError:
                    # No reader has acquired the registry lock. Retract only
                    # this still-open new record before reporting non-enrollment.
                    try:
                        if not os.path.samestat(os.fstat(fd), os.stat(name, dir_fd=db, follow_symlinks=False)):
                            raise UpdateUncertain('new approval record changed; reconcile on host')
                        os.unlink(name, dir_fd=db)
                        os.fsync(db)
                    except OSError as error:
                        raise UpdateUncertain('enrollment outcome uncertain; reconcile on host') from error
                    raise
        finally:
            if not published:
                os.unlink(scratch, dir_fd=db)


def forget(store, primary):
    """Revoke by the original host path, even if it no longer exists."""
    disjoint(store, primary)
    with registry(store, writing=True) as db:
        os.unlink(key(primary), dir_fd=db)
        try:
            os.fsync(db)
        except OSError as error:
            raise UpdateUncertain('revocation durability uncertain; reconcile on host') from error


def identify(store, checkout):
    return _identify(store, checkout, shared_git=False)


def identify_shared_git(store, checkout):
    """Observe the approved common directory, not a path supplied by the worktree."""
    return _identify(store, checkout, shared_git=True)


def _identify(store, checkout, *, shared_git):
    disjoint(store, checkout)
    with registry(store) as db, ExitStack() as stack:
        target = trusted_directory(stack, checkout)
        match = None
        # Every candidate comes from the host store. A valid forward pointer
        # cannot break a tie between backlinks in different enrolled repositories.
        for name in grant_names(db):
            grant = read_grant(db, name)
            primary = recorded_primary(grant, name, shared_git=shared_git)
            disjoint(store, primary)
            with ExitStack() as item:
                root = trusted_directory(item, primary)
                with reg.host_selection(checkout, primary / '.git') as selection:
                    if (not os.path.samestat(os.fstat(target), os.fstat(selection.checkout_fd))
                            or document(primary, selection.common_fd, root, shared_git=shared_git) != grant):
                        raise Refused('approved repository identity changed')
                    check_common(selection.common_fd)
                    try:
                        os.stat('worktrees', dir_fd=selection.common_fd, follow_symlinks=False)
                    except FileNotFoundError:
                        continue  # An ordinary primary may have no linked worktrees yet.
                    try:
                        admin = selection.verify()
                    except reg.NoRegistration:
                        continue
                    if match is not None:
                        raise Refused('ambiguous registered checkout')
                    match = selection.common if shared_git else admin
        if match is None:
            raise Refused('repository not approved for this checkout')
        return match


MAX_APPROVALS = 32


def grant_names(db):
    with os.scandir(db) as entries:
        for count, entry in enumerate(entries, 1):
            if count > MAX_APPROVALS or not re.fullmatch('[0-9a-f]{64}', entry.name):
                raise Refused('invalid or oversized approval store')
            yield entry.name


def valid_identity(value):
    return (type(value) is list and len(value) == 3
            and all(type(n) is int and n >= 0 for n in value[:2])
            and type(value[2]) is str and 0 < len(value[2]) <= 64)


def recorded_primary(raw, name, *, shared_git=False):
    try:
        data = json.loads(raw)
        primary = Path(data['primary'])
        fields = {'version', 'primary', 'root_id', 'git_id'}
        if shared_git:
            fields.add('permission')
        if (set(data) == fields and type(data['version']) is int and data['version'] == (2 if shared_git else 1)
                and (not shared_git or data['permission'] == 'pi-shared-git-rw')
                and data['primary'] == str(primary) and primary.anchor == '/'
                and '..' not in primary.parts and key(primary) == name
                and all(valid_identity(data[k]) for k in ('root_id', 'git_id'))
                and json.dumps(data, sort_keys=True).encode() == raw):
            return primary
    except (ValueError, TypeError, KeyError, RecursionError):
        pass
    raise Refused('invalid repository approval')
