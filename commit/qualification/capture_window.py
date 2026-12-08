"""WT-03 fixture experiment, not a repository opener or recovery service.

Only for the generated local files-backend fixture and its standalone index.
Only the live fixture owner releases its own index marker. There is no stale
lock cleanup, commit command, or launcher integration.
"""
from contextlib import contextmanager
import os
import select
import subprocess
import time

import host_baseline as baseline
from private_staging import fixture_source


WAIT = 5


def start_verifier(source, *, stdin=subprocess.PIPE):
    # Only the host-side test owns the command pipe. No repository hooks or shell.
    argv, env = baseline.git_invocation(source.path, "update-ref", "--stdin", repository=source)
    return subprocess.Popen(argv, cwd=source.path, env=env, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def wait_prepared(process):
    expected = b"start: ok\nprepare: ok\n"
    seen = b""
    deadline = time.monotonic() + WAIT
    while seen != expected:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([process.stdout], [], [], left)[0]:
            raise RuntimeError("Timed out waiting for fixture Git to prepare")
        part = os.read(process.stdout.fileno(), len(expected) - len(seen))
        if not part:
            # Native update-ref has finished reporting the unsuccessful prepare.
            _, err = process.communicate(timeout=WAIT)
            raise RuntimeError(f"Fixture Git refused prepare: {err.decode(errors='replace').strip()}")
        seen += part
        baseline.require(expected.startswith(seen), "Unexpected Git transaction response")


@contextmanager
def observe(fixture, slot):
    source, expected = fixture_source(fixture, slot)
    lock = source.git_dir / "index.lock"
    try:
        owner = lock.open("xb")
    except FileExistsError as error:
        raise RuntimeError(f"Busy fixture index: {lock}") from error
    with owner:
        try:
            with observe_refs(source, expected) as observation:
                yield observation
        finally:
            # In this controlled fixture all writers respect live Git locks. The fd
            # stays open through cleanup. This is NOT a race-free unlink or a recipe
            # for recovering an orphan in a real checkout.
            if not os.path.samestat(os.fstat(owner.fileno()), lock.lstat()):
                raise RuntimeError(f"Fixture index lock changed; left untouched: {lock}")
            lock.unlink()


@contextmanager
def observe_refs(source, expected):
    branch = f"refs/heads/{expected}"
    parent = baseline.fixture_git(source, "rev-parse", "HEAD", timeout=WAIT).strip()
    process = start_verifier(source)
    try:
        process.stdin.write(f"start\nverify HEAD {parent}\nprepare\n".encode("ascii"))
        process.stdin.flush()
        wait_prepared(process)
        baseline.require(baseline.fixture_git(source, "symbolic-ref", "HEAD", timeout=WAIT).strip() == branch,
                         "Fixture is no longer on the expected branch")
        with baseline.regular_file(source.git_dir / "index").open("rb") as index:
            yield branch, parent, index
        # A Git worktree move can succeed while the refs are locked. This
        # catches a lasting registration change, not a move away and back.
        try:
            baseline.metadata(source)
        except (OSError, RuntimeError) as error:
            raise RuntimeError(f"Fixture registration changed or metadata unavailable: {error}") from error
    finally:
        try:
            if process.returncode is None:
                # Explicit start, never commit. EOF asks Git to abort even on cancellation.
                _, err = process.communicate(timeout=WAIT)
                baseline.require(process.returncode == 0, f"Verify-only Git failed: {err.decode(errors='replace')}")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=WAIT)
            for pipe in (process.stdin, process.stdout, process.stderr):
                pipe.close()
