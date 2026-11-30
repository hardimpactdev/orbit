"""instance:destroy's cases resolve each to its own steps: the Swamp merge interleave (ORB-6526) beside the work read before it, and the
clone lifecycle's removal scenarios."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import spec  # noqa: E402

PROOF = Path(__file__).resolve().parents[2]


class DestroyCasesTest(unittest.TestCase):
    def test_the_merge_interleave_and_the_work_read_are_separate_cases(self):
        cases = {case.id: [step.name for step in spec.case_steps(case)]
                 for case in spec.load(PROOF / 'instance' / 'destroy.cases.yaml', PROOF / 'batches.yaml').cases}

        self.assertEqual(cases['route-withdrawal-after-swamp-merge'],
                         ['route_fixture', 'clone_create', 'route_create', 'route_swamp_merge', 'route_clone_destroy', 'clone_cleanup'])
        self.assertIn('clone_work', cases['work-read-before-remove'])
        self.assertNotIn('route_swamp_merge', cases['work-read-before-remove'])


    def test_the_clone_lifecycle_runs_each_removal_scenario_as_its_own_act(self):
        case = next(case for case in spec.load(PROOF / 'instance' / 'destroy.cases.yaml', PROOF / 'batches.yaml').cases
                    if case.id == 'signed-and-swamp-clone-lifecycle')
        destroys = [(step.args['name'], step.args['via'], step.args.get('fault')) for step in spec.case_steps(case) if step.name == 'clone_destroy']

        # A plain clone with its ufw rule beside the live sibling, a dropped receipt, a held volume, a really failed create, and Swamp.
        self.assertEqual(destroys, [('signed', 'engine', None), ('interrupted', 'engine', 'receipt'), ('retry', 'engine', 'held-volume'),
                                    ('broken', 'engine', 'failed-create'), ('fallback', 'swamp', None)])
        self.assertIn('clone_create_failed', [step.name for step in spec.case_steps(case)])
        self.assertTrue(all(step.args['sibling'] == 'sibling' for step in spec.case_steps(case) if step.name == 'clone_destroy'))


    def test_an_unaddressable_rule_refuses_before_the_stop_beside_a_sibling(self):
        case = next(case for case in spec.load(PROOF / 'instance' / 'destroy.cases.yaml', PROOF / 'batches.yaml').cases
                    if case.id == 'unaddressable-rule-refused-before-stop')
        destroys = [(step.args['name'], step.args['via'], step.args.get('fault'), step.args['sibling'])
                    for step in spec.case_steps(case) if step.name == 'clone_destroy']

        self.assertEqual(destroys, [('ruled', 'engine', 'unaddressable-rule', 'sibling'), ('legacy', 'engine', 'legacy-rule', 'sibling')])
        self.assertEqual([step.args['name'] for step in spec.case_steps(case) if step.name == 'clone_create'], ['sibling', 'ruled', 'legacy'])


    def test_real_copy_shapes_run_the_work_read_and_the_destroy(self):
        cases = {case.id: case for case in spec.load(PROOF / 'instance' / 'destroy.cases.yaml', PROOF / 'batches.yaml').cases}
        steps = lambda case_id: [(step.name, step.args) for step in spec.case_steps(cases[case_id])]  # noqa: E731

        shapes = steps('work-read-real-copy-shapes')
        self.assertEqual(cases['work-read-real-copy-shapes'].batch, 'fresh-fleet')
        self.assertIn(('clone_shape', {'name': 'owned', 'shape': 'foreign-git'}), shapes)
        self.assertIn(('clone_shape', {'name': 'hooked', 'shape': 'hooks'}), shapes)
        self.assertIn(('clone_work_shapes', {'names': ['owned', 'hooked']}), shapes)
        self.assertEqual([args['name'] for name, args in shapes if name == 'clone_conn_destroy'], ['owned', 'hooked'])
        # The Route-owning destroys run against both shapes too, on the engine and on Swamp.
        self.assertIn(('clone_shape', {'name': 'owner', 'shape': 'hooks'}), steps('route-owning-clone'))
        self.assertIn(('clone_shape', {'name': 'legacy', 'shape': 'foreign-git'}), steps('route-owning-clone'))

        ruled = [args for name, args in steps('unaddressable-rule-refused-before-stop') if name == 'clone_destroy']
        self.assertEqual([(args['name'], args.get('fault')) for args in ruled], [('ruled', 'unaddressable-rule'), ('legacy', 'legacy-rule')])

        owned = steps('database-owning-clone')
        self.assertEqual(cases['database-owning-clone'].batch, 'fresh-fleet')
        self.assertIn(('clone_database', {'name': 'owner'}), owned)
        self.assertIn(('clone_destroy', {'name': 'owner', 'via': 'swamp', 'sibling': 'sibling'}), owned)
        self.assertTrue(all(case.timeout <= 1200 for case in cases.values()))


if __name__ == '__main__':
    unittest.main()
