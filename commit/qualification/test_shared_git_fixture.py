import copy
from pathlib import Path
import tempfile
import unittest

import shared_git_fixture as p


class SharedFixtureTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.primary, self.linked = p.make_fixture(self.root)
        self.before = p.state(self.primary, self.linked)

    def test_partial_staging_is_independent(self):
        a, b = self.before['primary'], self.before['linked']
        self.assertEqual(a['head'], b['head'])
        self.assertNotEqual(a['tree'], b['tree'])
        self.assertTrue(all(x['unstaged'] and x['staged'] for x in (a, b)))
        self.assertEqual((a['branch'], b['branch']), ('refs/heads/main', 'refs/heads/feature-a'))

    def test_decline_checks_tool_result_and_both_indexes(self):
        with self.assertRaises(RuntimeError): p.check_decline(self.before, self.before)
        after = copy.deepcopy(self.before)
        after['receipt'] = {'committed': False, 'reason': 'cancelled', 'commit': None}
        p.check_decline(self.before, after)
        after['primary']['tree'] = 'changed'
        with self.assertRaises(RuntimeError): p.check_decline(self.before, after)

    def test_approval_needs_matching_host_tree_branch_and_receipt(self):
        after = copy.deepcopy(self.before)
        link = after['linked']
        parent, child = link['head'], 'a' * 40
        link.update(head=child, staged='', commit=f'tree {link["tree"]}\nparent {parent}\n\n{p.MESSAGE}\n')
        after['refs'] = [f'refs/heads/feature-a {child}', f'refs/heads/main {parent}']
        after['receipt'] = dict(committed=True, reason=None, commit=child)
        p.check_approve(self.before, after)
        for section, field, wrong in [('linked', 'commit', link['commit'].replace(link['tree'], '0' * 40)),
                                      ('linked', 'branch', 'refs/heads/main'), ('receipt', 'commit', parent),
                                      ('primary', 'index', ''), ('linked', 'unstaged', '')]:
            with self.subTest(section=section, field=field):
                changed = copy.deepcopy(after)
                changed[section][field] = wrong
                with self.assertRaises(RuntimeError): p.check_approve(self.before, changed)

    def test_never_generate_in_nonempty_directory(self):
        with self.assertRaises(RuntimeError): p.make_fixture(self.root)

    def test_generated_exception_never_accepts_substituted_pointer(self):
        (self.linked.path / '.git').write_text('gitdir: /unselected\n')
        with self.assertRaises(ValueError):
            p.make_bundle(Path(__file__).resolve().parents[1] / 'extension', Path(__file__).with_name('fixture_ui.ts'), self.root / 'bundle', self.primary, self.linked)


if __name__ == '__main__':
    unittest.main()
