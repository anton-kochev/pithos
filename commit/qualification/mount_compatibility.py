"""Read-only WT-03 check for host-selected, settled fixture bind sources.

This is not Docker discovery, a reservation, or evidence that a container exited.
Include every outstanding or proposed host bind, regardless of destination or
mode: even a read-only bind must not export the store or common Git metadata.
"""
from contextlib import ExitStack
from pathlib import Path
import stat

import repository_approval as approvals
from host_registration import DIRECTORY, Refused, open_at


def identity_chain(path):
    if (not isinstance(path, Path) or path.anchor != '/' or '..' in path.parts
            or len(path.parts) > 128 or '\0' in str(path)):
        raise Refused('expected a bounded absolute host path')
    chain = []
    try:
        for part in (*reversed(path.parents), path):
            info = part.lstat()
            if not (stat.S_ISDIR(info.st_mode) or
                    (part == path and stat.S_ISREG(info.st_mode) and info.st_nlink == 1)):
                raise Refused('unsupported host source type or link')
            chain.append((info.st_dev, info.st_ino))
    except OSError as error:
        raise Refused('cannot establish host source identity') from error
    return tuple(chain)


def overlaps(source, protected):
    return source[-1] in protected or protected[-1] in source


def check(store, outstanding, *, proposed=(), enrolling=None):
    """Check one topology, without creating an approval or promising a future mount."""
    if (not isinstance(outstanding, tuple) or not isinstance(proposed, tuple)
            or len(outstanding) + len(proposed) > 256):
        raise Refused('need a bounded host bind inventory')
    sources = tuple(identity_chain(path) for path in outstanding + proposed)
    store_ids = identity_chain(store)
    if any(overlaps(source, store_ids) for source in sources):
        raise Refused('bind overlaps approval store')
    with approvals.registry(store) as db:
        primaries = {}
        for name in approvals.grant_names(db):
            grant = approvals.read_grant(db, name)
            primaries[approvals.recorded_primary(grant, name)] = grant
        if enrolling is not None:
            primaries.setdefault(enrolling, None)
        for primary, grant in primaries.items():
            approvals.disjoint(store, primary)
            common = identity_chain(primary / '.git')
            if any(overlaps(source, common) for source in sources):
                raise Refused('bind overlaps common Git metadata')
            with ExitStack() as stack:
                root = approvals.trusted_directory(stack, primary)
                git = open_at(stack, '.git', DIRECTORY, root)
                if grant is not None and approvals.document(primary, git, root) != grant:
                    raise Refused('approved repository identity changed')
