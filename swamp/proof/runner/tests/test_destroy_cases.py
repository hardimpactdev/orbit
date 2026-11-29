"""instance:destroy's cases resolve each to its own steps: the Swamp merge interleave (ORB-6526) beside the work read before it."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import spec  # noqa: E402

PROOF = Path(__file__).resolve().parents[2]


class DestroyCasesTest(unittest.TestCase):
    def test_the_merge_interleave_and_the_work_read_are_separate_cases(self):
        cases = {case['id']: [step['name'] for step in spec.case_steps(case)]
                 for case in spec.load(PROOF / 'instance' / 'destroy.cases.yaml', PROOF / 'batches.yaml').cases}

        self.assertEqual(cases['route-withdrawal-after-swamp-merge'],
                         ['route_fixture', 'clone_create', 'route_create', 'route_swamp_merge', 'route_clone_destroy', 'clone_cleanup'])
        self.assertIn('clone_work', cases['work-read-before-remove'])
        self.assertNotIn('route_swamp_merge', cases['work-read-before-remove'])


if __name__ == '__main__':
    unittest.main()
