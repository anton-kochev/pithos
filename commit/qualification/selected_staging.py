"""WT-03 selected-object experiment. Only for small generated SHA-1 fixtures.

The caller keeps other Git writers off the selected target until the capture
ends. There is no launcher integration, user repository input or host writer.
"""
from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import Literal
import re
import shutil
import subprocess
import tempfile

import host_baseline as baseline
from capture_window import observe
from private_staging import fixture_source


@dataclass(frozen=True)
class Selection:
    slot: int | Literal['primary']
    checkout: Path
    branch: str
    parent: str
    index: bytes


def pin(fixture, slot):
    with observe(fixture, slot) as (branch, parent, index):
        source = fixture.primary if slot == 'primary' else fixture.linked[slot]
        return Selection(slot, source.path, branch, parent, index.read())


def run_git(repo, *args, data=None, index=None):
    argv, env = baseline.git_invocation(repo.path, *args, repository=repo)
    env['GIT_NO_REPLACE_OBJECTS'] = '1'
    if index is not None:
        env['GIT_INDEX_FILE'] = str(index)
    result = subprocess.run(argv, cwd=repo.path, env=env, input=data, capture_output=True, timeout=10)
    baseline.require(result.returncode == 0, f"Fixture Git {args[0]} failed: {result.stderr.decode(errors='replace')}")
    return result.stdout


def materialize(fixture, selected):
    source, expected = fixture_source(fixture, selected.slot)
    baseline.require((source.path, f'refs/heads/{expected}') == (selected.checkout, selected.branch)
                     and re.fullmatch('[0-9a-f]{40}', selected.parent), 'Unexpected selected fixture')
    root = Path(tempfile.mkdtemp(prefix='selected-stage-', dir=fixture.root)).resolve()
    try:
        baseline.git(root, 'init', '--quiet', '--template=', f'--initial-branch={expected}')
        gitdir = root / '.git'
        index = gitdir / 'index'
        index.write_bytes(selected.index)
        private = baseline.Checkout(source.path, gitdir, gitdir, (gitdir / 'config').read_bytes(), (),
                                    ((source.path, baseline.identity(source.path)), (gitdir, baseline.identity(gitdir))))
        # --indexed-objects includes cached trees and blobs not reachable from HEAD.
        # Without --single-worktree Git can also enumerate the other worktree's index.
        oids = run_git(source, 'rev-list', '--objects', '--no-object-names', '--single-worktree',
                       '--indexed-objects', selected.parent, '--', index=index)
        objects = set(oids.splitlines())
        baseline.require(selected.parent.encode() in objects and all(re.fullmatch(b'[0-9a-f]{40}', oid) for oid in objects),
                         'Invalid fixture object list')
        pack = run_git(source, 'pack-objects', '--stdout', '--threads=1', data=oids)
        run_git(private, 'index-pack', '--stdin', '--strict', data=pack)
        run_git(private, 'update-ref', selected.branch, selected.parent)
        run_git(private, 'fsck', '--full', '--no-reflogs')
        imported = run_git(private, 'cat-file', '--batch-all-objects', '--batch-check=%(objectname)')
        baseline.require(set(imported.splitlines()) == objects, 'Unexpected private object set')
        baseline.require(pin(fixture, selected.slot) == selected, 'Selected fixture state changed during import')
        return private
    except BaseException:
        shutil.rmtree(root)
        raise
