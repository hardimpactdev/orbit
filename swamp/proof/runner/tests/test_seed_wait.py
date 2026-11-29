"""A fixture's Project names its public repository with the HTTPS port written out, so the Gateway reads no GitHub API for it, and
its default create waits its Operation's run budget: its seed step builds a Laravel default's PHP symbol index first."""
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
from clone_lifecycle import CloneLane, ProofFailure, anonymous_origin  # noqa: E402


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


class AnonymousOriginTest(unittest.TestCase):
    def test_the_fixture_project_names_the_port_form_origin(self):
        lane = CloneLane.__new__(CloneLane)
        lane.prefix, lane.ROOT = 'proof-clones-test', 'src'
        lane.identify = mock.Mock()
        lane.api = mock.Mock(side_effect=Stop)
        with self.assertRaises(Stop):
            lane.setup('https://github.com/laravel/react-starter-kit.git', 'main', 'laravel-app', 'public')
        self.assertEqual(lane.api.call_args.args[2]['repository_url'], 'https://github.com:443/laravel/react-starter-kit.git')

    def test_a_repository_off_github_refuses(self):
        with self.assertRaises(ProofFailure):
            anonymous_origin('https://gitlab.com/laravel/prompts.git')


if __name__ == '__main__':
    unittest.main()
