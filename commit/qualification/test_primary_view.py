"""WT-03 controls on real, disposable working files. These are NOT sandbox tests."""
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import tempfile
import unittest

import host_baseline as base
import selected_staging as selected


class PrimaryViewTests(unittest.TestCase):
    def test_linking_existing_files_is_not_a_live_filtered_root(self):
        with tempfile.TemporaryDirectory(prefix='pithos-entry-view-') as tmp:
            fixture = base.prepare(Path(tmp))
            host = fixture.primary.path
            real_git = base.metadata(fixture.primary)
            view = fixture.root / 'files-only'
            view.mkdir()
            for entry in host.iterdir():
                if entry.name != '.git':
                    self.assertTrue(entry.is_file())
                    os.link(entry, view / entry.name)
            self.assertFalse((view / '.git').exists())
            name = 'plain.txt'
            (view / name).write_text('peer in-place edit\n')
            self.assertEqual((host / name).read_bytes(), (view / name).read_bytes())
            (host / 'editor-temp').write_text('host atomic save\n')
            (host / 'editor-temp').replace(host / name)
            self.assertEqual((view / name).read_text(), 'peer in-place edit\n')
            (view / 'draft').write_text('new on peer\n')
            (view / 'draft').rename(view / 'ready')
            self.assertFalse((host / 'ready').exists())
            (view / name).unlink()
            self.assertEqual((host / name).read_text(), 'host atomic save\n')
            self.assertEqual(base.metadata(fixture.primary), real_git)

    def test_primary_and_linked_stage_independently_on_their_live_working_files(self):
        with tempfile.TemporaryDirectory(prefix='pithos-primary-view-') as tmp:
            fixture = base.prepare(Path(tmp))
            sources = (fixture.primary, fixture.linked[0])
            primary_file = fixture.primary.path / 'plain.txt'
            partially_staged = base.SAMPLE.replace('original first line', 'primary staged line')
            primary_file.write_text(partially_staged)
            base.fixture_git(fixture.primary, 'add', '--', 'plain.txt')
            primary_file.write_text(partially_staged.replace('original last line', 'primary unstaged line'))

            before = [base.snapshot(repo) for repo in sources]
            self.assertEqual(before[0]['head'], before[1]['head'])
            self.assertNotEqual(before[0]['branch'], before[1]['branch'])
            views = [selected.materialize(fixture, selected.pin(fixture, slot)) for slot in ('primary', 0)]
            partial_blobs = [base.fixture_git(repo, 'rev-parse', ':plain.txt').strip() for repo in sources]
            self.assertNotEqual(*partial_blobs)
            for i, view in enumerate(views):
                self.assertTrue(before[i]['diff'] and before[i]['cached_diff'])
                base.unchanged(before[i], base.snapshot(view), ('branch', 'head', 'index', 'staged',
                                                               'index_flags', 'diff', 'cached_diff', 'status', 'files'))
                objects = base.fixture_git(view, 'cat-file', '--batch-all-objects', '--batch-check=%(objectname)').splitlines()
                self.assertIn(partial_blobs[i], objects)
                self.assertNotIn(partial_blobs[1 - i], objects)

            def edit_and_stage(i):
                # Two names for the same live fixture checkout. This controls the
                # filesystem semantics a future filtered mount must reproduce.
                host, peer = sources[i].path, views[i].path
                (peer / 'draft').write_text('from editor\n')
                (peer / 'draft').rename(peer / 'live.txt')
                self.assertFalse((host / 'draft').exists())
                self.assertEqual((host / 'live.txt').read_text(), 'from editor\n')
                content = f'atomic save on host {i}\n'
                (host / 'editor-temp').write_text(content)
                (host / 'editor-temp').replace(host / 'live.txt')
                self.assertEqual((peer / 'live.txt').read_text(), content)
                base.fixture_git(views[i], 'add', '--', 'live.txt')
                self.assertEqual(base.fixture_git(views[i], 'show', ':live.txt'), content)
                (peer / 'live.txt').unlink()
                self.assertFalse((host / 'live.txt').exists())
                return base.fixture_git(views[i], 'rev-parse', ':live.txt').strip()

            with ThreadPoolExecutor(max_workers=2) as pool:
                new_blobs = list(pool.map(edit_and_stage, range(2)))
            self.assertNotEqual(*new_blobs)
            for i, view in enumerate(views):
                objects = base.fixture_git(view, 'cat-file', '--batch-all-objects', '--batch-check=%(objectname)').splitlines()
                self.assertIn(new_blobs[i], objects)
                self.assertNotIn(new_blobs[1 - i], objects)
                staged = base.fixture_git(view, 'ls-files', '--stage', '-z')
                expected = before[i]['staged'] + f'100644 {new_blobs[i]} 0\tlive.txt\0'
                self.assertCountEqual(staged.split('\0'), expected.split('\0'))
                self.assertEqual(base.snapshot(sources[i]), before[i])

            # Git trusts the private directory locally as an ordinary repo. Its
            # main ref is not the host main ref; the shared .git remains visible
            # to this unconfined process even when Git is pointed elsewhere.
            private = views[0]
            paths = base.fixture_git(private, 'rev-parse', '--path-format=absolute', '--git-dir', '--git-common-dir',
                                     '--git-path', 'refs/heads/main').splitlines()
            self.assertEqual(list(map(Path, paths)), [private.git_dir, private.git_dir, private.git_dir / 'refs/heads/main'])
            self.assertFalse(Path(paths[-1]).samefile(fixture.primary.git_dir / 'refs/heads/main'))
            self.assertTrue((private.path / '.git').samefile(fixture.primary.common_dir))


if __name__ == '__main__':
    unittest.main()
