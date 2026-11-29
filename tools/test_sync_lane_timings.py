"""The sync proof lane times only the engine steps that were sent: a step the engine settled without an order, such as a skipped
`approved` read or the import of a copy that held the head, has a `done_ms` but no `first_sent_ms` (proof 37279)."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / 'swamp-proof-guest'))
from clone_lifecycle import step_timings  # noqa: E402


class SyncLaneTimingsTest(unittest.TestCase):
    def test_times_sent_steps_and_skips_settled_ones(self):
        steps = [{'name': 'fetch', 'first_sent_ms': 100, 'done_ms': 760}, {'name': 'approved', 'first_sent_ms': None, 'done_ms': 900},
                 {'name': 'paths', 'first_sent_ms': 900, 'done_ms': None}, {'name': 'sync', 'first_sent_ms': 950, 'done_ms': 950}]
        self.assertEqual(step_timings(steps), {'fetch': 660, 'sync': 0})


if __name__ == '__main__':
    unittest.main()
