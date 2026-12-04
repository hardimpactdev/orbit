"""The planner reads proof inputs as the Gateway does; ProofParserParityTest runs the same corpus against the Gateway."""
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

    def test_proof_yaml(self):
        for entry in CORPUS['yaml']:
            with self.subTest(entry['name']):
                if entry.get('error') or entry.get('planner_refuses'):
                    # Fail closed: the planner refuses whatever the Gateway refuses, and the few constructs it cannot mirror.
                    with self.assertRaisesRegex(ValueError, 'proof.selection_invalid'):
                        plan.gateway_yaml(entry['text'], 'cases.yaml')
                    continue
                value = plan.gateway_yaml(entry['text'], 'cases.yaml')
                self.assertEqual(value.get('command'), entry['command'])
                self.assertEqual(plan.empty_cases(value), entry['empty_cases'])

    def test_edits(self):
        """An edit the planner cannot read never ends as "nothing changed"; it ignores only what Symfony ignores too."""
        for entry in CORPUS['edits']:
            with self.subTest(entry['name']):
                try:
                    seen = plan.gateway_yaml(entry['before'], 'cases.yaml') != plan.gateway_yaml(entry['after'], 'cases.yaml')
                except ValueError:
                    self.assertEqual(entry['planner'], 'refused')  # Fails closed, as every refused file does.
                    continue
                unseen = plan.unseen_edit(entry['before'], entry['after'], 'cases.yaml')
                self.assertEqual('seen' if seen else 'unseen' if unseen else 'ignored', entry['planner'])
                if entry['planner'] == 'ignored':
                    self.assertEqual(entry['gateway'], 'same')

    def test_a_refused_cases_file_never_skips_proof(self):
        file = 'swamp/proof/demo/run.cases.yaml'
        for entry in CORPUS['yaml']:
            if not (entry.get('error') or entry.get('planner_refuses')):
                continue
            with self.subTest(entry['name']):
                with self.assertRaisesRegex(ValueError, 'proof.selection_invalid'):
                    plan.proof_cases(['apps/demo/run.php'], f'apps/** demo:run\n{file} demo:run', lambda ref, path: entry['text'], [file])


if __name__ == '__main__':
    unittest.main()
