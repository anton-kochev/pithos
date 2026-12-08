"""Read-only POSIX worktree registration experiment. Not a launcher or mount grant."""
from contextlib import contextmanager, ExitStack
from pathlib import Path
import os
import stat


class Refused(ValueError):
    pass


class NoRegistration(Refused):
    """The approved registry contains no backlink for this checkout."""


DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
MAX_RECORD = 4096
MAX_REGISTRATIONS = 256


def open_at(stack, name, flags, parent=None):
    fd = os.open(name, flags, dir_fd=parent)
    stack.callback(os.close, fd)
    return fd


def open_directory(stack, path):
    if path.anchor != "/" or ".." in path.parts:
        raise Refused("expected an absolute host directory without traversal")
    fd = open_at(stack, "/", DIRECTORY)
    for component in path.parts[1:]:
        fd = open_at(stack, component, DIRECTORY, fd)
    return fd


def record(parent, name):
    info = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > MAX_RECORD:
        raise Refused(f"expected a small regular registration file: {name}")
    with ExitStack() as stack:
        fd = open_at(stack, name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, parent)
        opened = os.fstat(fd)
        if not os.path.samestat(info, opened):
            raise Refused(f"registration file replaced: {name}")
        data = os.read(fd, MAX_RECORD + 1)
        if len(data) != info.st_size or len(data) > MAX_RECORD:
            raise Refused(f"incomplete registration file: {name}")
        return data


def backlink(admin):
    value = record(admin, "gitdir")
    path = value[:-1]
    if (not path.startswith(b"/") or not value.endswith(b"/.git\n")
            or any(c in path for c in (b"\n", b"\r", b"\0"))
            or any(part in (b"", b".", b"..") for part in path[1:].split(b"/"))):
        raise Refused("unsupported reverse record in the host registry")
    return path


class _Selection:
    def __init__(self, path, checkout_fd, common, common_fd):
        self.path, self.checkout_fd = path, checkout_fd
        self.common, self.common_fd = common, common_fd

    def verify(self):
        try:
            return self._registered_admin()
        except OSError as error:
            raise Refused(f"cannot verify host registration: {error}") from error

    def _registered_admin(self):
        if self.checkout_fd is None:
            raise Refused("host selection has closed")
        pointer = record(self.checkout_fd, ".git")
        # Accept exactly one LF terminator. CR/LF within the admin name can
        # make raw byte equality disagree with Git's gitfile parsing.
        if not pointer.endswith(b"\n") or any(c in pointer[:-1] for c in (b"\r", b"\n", b"\0")):
            raise Refused("unsupported forward record in the selected checkout")
        with ExitStack() as stack:
            registrations = open_at(stack, "worktrees", DIRECTORY, self.common_fd)
            expected = os.fsencode(self.path / ".git")
            match = None
            # Search the host's records first. The checkout pointer is only data
            # to compare; it never supplies a path to open on the host.
            with os.scandir(registrations) as entries:
                for count, entry in enumerate(entries, 1):
                    if count > MAX_REGISTRATIONS:
                        raise Refused("too many registrations for this probe")
                    with ExitStack() as item:
                        admin = open_at(item, entry.name, DIRECTORY, registrations)
                        if backlink(admin) != expected:
                            continue
                        if match is not None:
                            raise Refused("ambiguous host registration")
                        if record(admin, "commondir") != b"../..\n":
                            raise Refused("unsupported commondir for this registration")
                        match = self.common / "worktrees" / entry.name
            # The pinned descriptors still work after a rename, but the host would
            # later use the original path. Compare the two before reporting a match.
            for path, pinned in ((self.path, self.checkout_fd), (self.common, self.common_fd)):
                current = open_directory(stack, path)
                if not os.path.samestat(os.fstat(pinned), os.fstat(current)):
                    raise Refused(f"host directory changed: {path}")
        if match is None:
            raise NoRegistration("no registration points back to the selected checkout")
        if pointer != b"gitdir: " + os.fsencode(match) + b"\n":
            raise Refused("registration does not point back to the selected checkout")
        return match


@contextmanager
def host_selection(checkout: Path, common: Path):
    """Both paths must come from the host, never from checkout or container input."""
    if checkout == common or checkout in common.parents or common in checkout.parents:
        raise Refused("host checkout and common directory overlap")
    with ExitStack() as stack:
        try:
            selected = _Selection(checkout, open_directory(stack, checkout), common, open_directory(stack, common))
        except OSError as error:
            raise Refused(f"cannot open host selection: {error}") from error
        try:
            yield selected
        finally:
            selected.checkout_fd = None
