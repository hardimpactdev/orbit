"""The merge facts of a handoff check's commit, read by the commit phase's own function on a real repository."""
import os
import re
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

PHASE = Path(__file__).resolve().parents[1] / 'ansible/tasks/task-instance-workspace-phase.yml'
IDENTITY = {'GIT_AUTHOR_NAME': 't', 'GIT_AUTHOR_EMAIL': 't@t', 'GIT_COMMITTER_NAME': 't', 'GIT_COMMITTER_EMAIL': 't@t'}


def merge_facts(repo):
    """The phase's merge_facts, bound to REPO as the phase binds it to the copy's checkout."""
    source = re.search(r'\n      def merge_facts\(wrapped, default\):\n.*?\n\n\n', PHASE.read_text(), re.S).group(0)
    env = {'HOME': '/nonexistent', 'PATH': '/usr/local/bin:/usr/bin:/bin', 'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1'}
    scope = {'subprocess': subprocess, 'Path': Path, 'env': env, 'git_argv': ['/usr/bin/git', '-C', str(repo)]}
    exec(textwrap.dedent(source), scope)
    return scope['merge_facts']


class MergeFactsTest(unittest.TestCase):
    def setUp(self):
        self.folder = tempfile.TemporaryDirectory()
        self.repo = Path(self.folder.name)
        self.git('init', '-q', '-b', 'main')
        (self.repo / 'f.txt').write_text('a\nb\nc\nd\ne\nf\ng\nh\n')
        (self.repo / 'm.txt').write_text('x\n')
        self.git('add', '-A')
        self.git('commit', '-qm', 'base')
        self.base = self.git('rev-parse', 'HEAD')
        self.git('checkout', '-qb', 'task')
        (self.repo / 'f.txt').write_text('a\nB\nc\nd\ne\nf\ng\nh\n')
        self.git('commit', '-qam', 'task')
        self.approved = self.wrap()
        self.git('checkout', '-q', 'main')
        (self.repo / 'm.txt').write_text('x\ny\n')
        self.git('commit', '-qam', 'main')
        self.main = self.git('rev-parse', 'HEAD')
        self.git('checkout', '-q', 'task')
        self.git('merge', '-q', '--no-edit', 'main')
        self.merge = self.git('rev-parse', 'HEAD')

    def tearDown(self):
        self.folder.cleanup()

    def git(self, *args):
        return subprocess.run(['git', '-C', str(self.repo)] + list(args), capture_output=True, check=True,
                              env={**os.environ, **IDENTITY}).stdout.decode().strip()

    def wrap(self):
        """The check's own empty commit over HEAD, as the commit phase makes it."""
        self.git('commit', '-q', '--allow-empty', '-m', 'check')
        return self.git('rev-parse', 'HEAD')

    def test_a_clean_merge_keeps_the_task_diff_of_the_approved_commit(self):
        self.git('checkout', '-q', '--detach', self.approved)
        approved = merge_facts(self.repo)(self.approved, self.base)
        self.git('checkout', '-q', 'task')
        self.wrap()
        facts = merge_facts(self.repo)(self.merge, self.main)
        self.assertEqual(facts['parents'], [self.approved, self.main])
        self.assertEqual(facts['default_parents'], [self.main])
        self.assertTrue(facts['git_merge'])
        self.assertFalse(facts['tree_changed'])
        self.assertEqual(facts['patch_id'], approved['patch_id'])

    def test_a_replace_ref_never_changes_the_facts_of_the_published_objects(self):
        self.wrap()
        canonical = merge_facts(self.repo)(self.merge, self.main)
        # A replacement of the merge by a commit with other parents and another tree: publish pushes the canonical merge.
        fake = self.git('commit-tree', self.git('rev-parse', self.base + '^{tree}'), '-p', self.main, '-p', self.approved, '-m', 'fake')
        self.git('replace', self.merge, fake)
        self.assertEqual(merge_facts(self.repo)(self.merge, self.main), canonical)

    def test_a_graft_or_a_shallow_history_records_no_facts(self):
        self.wrap()
        grafts = self.repo / '.git/info/grafts'
        grafts.parent.mkdir(exist_ok=True)
        grafts.write_text(self.merge + ' ' + self.main + '\n')
        self.assertIsNone(merge_facts(self.repo)(self.merge, self.main))
        grafts.unlink()
        (self.repo / '.git/shallow').write_text(self.base + '\n')
        self.assertIsNone(merge_facts(self.repo)(self.merge, self.main))

    def test_a_candidate_that_wraps_another_commit_records_no_facts(self):
        self.wrap()
        self.assertIsNone(merge_facts(self.repo)(self.approved, self.main))


if __name__ == '__main__':
    unittest.main()
