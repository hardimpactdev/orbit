"""node:converge proof cases that once failed every proof run selecting node:converge, for reasons outside the command under test."""
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import runner
import spec
import steps
from fakes import FakeFleet, completed

PROOF = Path(__file__).resolve().parents[2]
REPO = PROOF.parents[1]


class ConvergeCasesTest(unittest.TestCase):
    def setUp(self):
        self.spec = spec.load(PROOF / 'node' / 'converge.cases.yaml', PROOF / 'batches.yaml')

    def test_the_whole_container_sleep_waits_for_its_clone_fixture(self):
        # fails_today does not stop a case; only waits does. Without the clone the signer returns no JSON: an infrastructure failure.
        self.assertNotIn('executor-whole-container-sleep', [case.id for case in self.spec.cases])
        self.assertIn('executor-sleep-clone', self.spec.waiting['executor-whole-container-sleep'].waits)

    def test_the_concurrent_ufw_routes_case_still_runs(self):
        self.assertIn('concurrent-ufw-routes', [case.id for case in self.spec.cases])


class UfwConcurrencyDigestTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.fleet = FakeFleet()
        self.run = runner.Run(self.fleet, self.spec_stub(), self.directory.name)
        self.sent = []
        self.fleet.sh = lambda node, command, timeout=60, stdin_text=None: self.sent.append((node, command)) or completed()

    @staticmethod
    def spec_stub():
        return spec.Spec('node:converge', 'node/converge', 'app-dev', ['gateway', 'app-prod'], [], [])

    def test_the_guest_gets_the_digest_of_the_delivered_agent_not_the_pin(self):
        # A build of the agent source differs from the pin; the agent refuses an envelope that names another digest.
        built = {'commit': 'b' * 40, 'artifacts': {'linux-x86_64': {'path': 'orbit-agent-linux-x86_64', 'sha256': 'c' * 64}}}
        pin = json.loads((REPO / 'apps/gateway/resources/agent/frozen-manifest.json').read_text())['artifacts']['linux-x86_64']['sha256']
        with patch.object(steps.fleet_module, 'candidate_delivery', return_value=(built, Path('/cache/build'), 'build')):
            self.assertEqual(steps.ufw_concurrency(self.run, {'on': 'app-dev'}), [])
        self.assertEqual(self.sent, [('app-dev', f'python3 - {"c" * 64}')])
        self.assertNotEqual(pin, 'c' * 64)

    def test_a_missing_delivery_is_an_infrastructure_failure(self):
        missing = steps.fleet_module.FleetError('no build delivery of the agent source')
        with patch.object(steps.fleet_module, 'candidate_delivery', side_effect=missing):
            with self.assertRaisesRegex(steps.Infra, 'no build delivery'):
                steps.ufw_concurrency(self.run, {'on': 'app-dev'})
        self.assertEqual(self.sent, [])


if __name__ == '__main__':
    unittest.main()
