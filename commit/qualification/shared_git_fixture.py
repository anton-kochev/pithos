"""Generated two-worktree control; never open a user-selected repository."""
import json
from pathlib import Path

import host_baseline as base
from host_registration import host_selection

MESSAGE = 'test: commit linked fixture hunk'
RECEIPT = '.fixture-result.json'


def make_fixture(root):
    root = Path(root).resolve(strict=True)
    base.require(not any(root.iterdir()), 'Use a new empty directory')
    main, linked = root / 'api', root / 'api-a'
    main.mkdir()
    base.git(main, 'init', '-q', '--template=', '--initial-branch=main')
    for key, value in [('user.name', 'Pithos fixture'), ('user.email', 'fixture@example.invalid'), ('commit.gpgSign', 'false')]:
        base.git(main, 'config', key, value)
    (main / 'partial.txt').write_text(base.SAMPLE)
    base.git(main, 'add', '--', 'partial.txt')
    base.git(main, 'commit', '-qm', 'test: seed disposable fixture')
    base.git(main, 'worktree', 'add', '-q', '-b', 'feature-a', str(linked))
    with host_selection(linked, main / '.git') as selection:
        selection.verify()
    repos = base.checkout(main), base.checkout(linked)
    for repo in repos:
        staged = base.SAMPLE.replace('original first line', repo.path.name + ' staged first line')
        (repo.path / 'partial.txt').write_text(staged)
        base.fixture_git(repo, 'add', '--', 'partial.txt')
        (repo.path / 'partial.txt').write_text(staged.replace('original last line', repo.path.name + ' unstaged last line'))
    return repos


def make_bundle(extension_source, ui_source, new_bundle_dir, primary, linked):
    common = primary.path / '.git'
    with host_selection(linked.path, common) as selected:
        admin = selected.verify()
    base.require(admin == linked.git_dir and primary.git_dir == common == linked.common_dir, 'Unexpected fixture layout')
    new_bundle_dir.mkdir()
    for name in ('src/commit.ts', 'src/plan-state.ts', 'skills/conventional-commit/SKILL.md', 'LICENSE', 'NOTICE.md'):
        source = base.regular_file(extension_source / name).read_bytes()
        if name == 'src/commit.ts':
            # Never weaken the shipped extension. This copy knows exactly one linked layout.
            old = b'if (paths[0] !== paths[1]) {'
            base.require(source.count(old) == 1, 'Workflow check changed; review prototype again')
            selected = [str(linked.path), str(admin), str(common)]
            source = source.replace(old, ('if (paths[0] !== paths[1] && JSON.stringify([ctx.cwd, ...paths]) !== '
                                         + json.dumps(json.dumps(selected, separators=(',', ':'), ensure_ascii=False)) + ') {').encode())
        out = new_bundle_dir / name
        out.parent.mkdir(exist_ok=True, parents=True)
        out.write_bytes(source)
    ui = base.regular_file(ui_source).read_text()
    base.require(ui.count('"__LINKED_FIXTURE__"') == 1, 'Missing fixture UI path marker')
    base.require(ui.count('"__PRIMARY_FIXTURE__"') == 1, 'Missing primary path marker')
    (new_bundle_dir / 'index.ts').write_text(ui.replace('"__LINKED_FIXTURE__"', json.dumps(str(linked.path)))
                                          .replace('"__PRIMARY_FIXTURE__"', json.dumps(str(primary.path))))


def state(primary, linked):
    with host_selection(linked.path, primary.path / '.git') as selection:
        base.require(selection.verify() == linked.git_dir, 'Registration changed')
    def capture(repo):
        def git(*args):
            return base.fixture_git(repo, *args)
        return dict(branch=git('symbolic-ref', 'HEAD').strip(), head=git('rev-parse', 'HEAD').strip(),
                    tree=git('write-tree').strip(), index=git('ls-files', '--stage', '-z'),
                    staged=git('diff', '--cached', '--binary', '--no-ext-diff', '--no-textconv'),
                    unstaged=git('diff', '--binary', '--no-ext-diff', '--no-textconv'),
                    work=base.regular_file(repo.path / 'partial.txt').read_text(), commit=git('cat-file', 'commit', 'HEAD'))
    receipt = linked.path / RECEIPT
    return dict(primary=capture(primary), linked=capture(linked), refs=base.fixture_git(primary, 'for-each-ref',
                '--format=%(refname) %(objectname)').splitlines(), receipt=json.loads(base.regular_file(receipt).read_text()) if base.present(receipt) else None)


def check_decline(before, after):
    base.require(after['receipt'] == dict(committed=False, reason='cancelled', commit=None), 'No explicit cancellation')
    base.require(all(before[k] == after[k] for k in ('primary', 'linked', 'refs')), 'Decline changed Git state')


def check_approve(before, after):
    a, b = before['linked'], after['linked']
    base.require(after['primary'] == before['primary'], 'Primary changed')
    base.require(b['branch'] == a['branch'] == 'refs/heads/feature-a' and b['head'] != a['head'], 'Wrong branch or no commit')
    base.require(after['receipt'] == dict(committed=True, reason=None, commit=b['head']), 'Missing matching tool result')
    expected_refs = {**dict(line.split(' ') for line in before['refs']), b['branch']: b['head']}
    base.require(after['refs'] == [f'{k} {v}' for k, v in sorted(expected_refs.items())], 'Unexpected ref changes')
    headers, sep, msg = b['commit'].partition('\n\n')
    for field, expected in [('tree', a['tree']), ('parent', a['head'])]:
        base.require([ln for ln in headers.splitlines() if ln.startswith(field+' ')] == [f'{field} {expected}'], f'Unexpected {field}')
    base.require(sep and msg == MESSAGE+'\n' and not b['staged'], 'Wrong message or residual staged changes')
    base.require(all(b[k] == a[k] for k in ('tree', 'index', 'unstaged', 'work')), 'Lost working changes or index')
