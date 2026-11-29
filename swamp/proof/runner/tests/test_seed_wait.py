"""A fixture's default create waits its Operation's run budget: its seed step builds a Laravel default's PHP symbol index first."""
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
from clone_lifecycle import CloneLane, ProofFailure  # noqa: E402


class Stop(Exception):
    pass


class SeedWaitTest(unittest.TestCase):
    def lane(self, budget):
        lane = CloneLane.__new__(CloneLane)
        lane.project, lane.node_id, lane.clones = 3, 2, {}
        lane.set_capability = mock.Mock()
        lane.admitted = mock.Mock(return_value={'id': 359, 'target_id': 4})
        lane.db = mock.Mock(return_value=[{'budget': budget}])
        lane.terminal = mock.Mock(side_effect=Stop)
        return lane

    def test_the_default_waits_its_run_budget(self):
        lane = self.lane(2430)
        with self.assertRaises(Stop):
            lane.create('default', 'swamp', seed=True)
        lane.terminal.assert_called_once_with(359, seconds=2430)
        self.assertIn('run_budget_seconds', lane.db.call_args.args[0])

    def test_a_clone_keeps_its_own_wait(self):
        lane = self.lane(2430)
        with self.assertRaises(Stop):
            lane.create('owner', 'engine')
        lane.terminal.assert_called_once_with(359)

    def test_a_default_without_a_budget_refuses(self):
        lane = self.lane(None)
        with self.assertRaises(ProofFailure):
            lane.create('default', 'swamp', seed=True)
        lane.terminal.assert_not_called()


if __name__ == '__main__':
    unittest.main()
