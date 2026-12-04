"""The planner reads selection lists as the Gateway does and skips only the cases-file edits Symfony skips; ProofParserParityTest runs the same corpus against the Gateway."""
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parent.parent
loader = importlib.machinery.SourceFileLoader('parity_plan', str(ROOT / 'bin/ci-build-plan'))
spec = importlib.util.spec_from_loader(loader.name, loader)
plan = importlib.util.module_from_spec(spec)
loader.exec_module(plan)
CORPUS = json.loads((ROOT / 'tools/fixtures/proof-parser-parity.json').read_text())


class ProofParserParityTest(unittest.TestCase):
    def test_selection_lists(self):
        for entry in CORPUS['selection']:
            with self.subTest(entry['name']):
                if entry.get('error'):
                    # The head's list and every earlier commit's list go through this one reader.
                    with self.assertRaisesRegex(ValueError, 'proof.selection_invalid'):
                        plan.selection_values(entry['list'])
                    with self.assertRaisesRegex(ValueError, 'proof.selection_invalid'):
                        plan.proof_run(['any/path'], entry['list'])
                    continue
                lines = plan.selection_values(entry['list'])
                for path, expected in entry['paths'].items():
                    matched = next((value for glob, value in lines if glob.fullmatch(path)), None)
                    self.assertEqual(matched, expected, path)
                    self.assertEqual(plan.proof_run([path], entry['list']), expected not in ('skip',) and not (expected or '').startswith('none:'), path)

    def test_edits(self):
        """Changed lines select the cases that hold them; the planner skips only edits Symfony reads as no change."""
        for entry in CORPUS['edits']:
            with self.subTest(entry['name']):
                try:
                    selected = sorted(plan.edited_cases(entry['before'], entry['after'])[0])
                except plan.Unmapped:
                    selected = 'file'
                self.assertEqual(selected, entry['planner'])
                if entry['gateway'] != 'same':
                    self.assertNotEqual(selected, [], 'an edit the Gateway reads must select a case')

    def test_the_corpus_skips_every_kind_of_edit_the_planner_skips(self):
        """Each skipped kind has an entry that ProofParserParityTest checks against Symfony."""
        skipped = {entry['name'] for entry in CORPUS['edits'] if entry['planner'] == []}
        for name in ('a comment line in a block sequence', 'a comment line at column 0 between cases', 'a changed comment',
                     'a blank line', 'a line of spaces', 'trailing spaces outside multi-line values', 'trailing blank lines'):
            self.assertIn(name, skipped)


if __name__ == '__main__':
    unittest.main()
