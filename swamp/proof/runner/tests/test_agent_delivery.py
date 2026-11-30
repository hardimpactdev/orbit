"""The agent under test (docs/cli/proof/proof.mdx#the-agent-under-test): the pin while the agent source is the pinned commit, else one build
of the agent source commit, cached by that commit, that every batch gives the nested Nodes and the nested Gateway's delivery manifest."""
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet as fleet_module
import runner as runner_module
from fakes import completed

PINNED = 'a' * 40
CHANGED = 'b' * 40
PIN = {'commit': PINNED, 'version': '0.56.0', 'artifacts': {
    'linux-x86_64': {'path': 'orbit-agent-linux-x86_64', 'sha256': '1' * 64, 'url': 'https://example.test/orbit-agent-linux-x86_64'},
    'executor-linux-x86_64': {'path': 'orbit-executor-linux-x86_64', 'sha256': '2' * 64, 'url': 'https://example.test/orbit-executor-linux-x86_64'}}}
BUILT = {'commit': CHANGED, 'version': '0.57.0', 'artifacts': {
    'linux-x86_64': {'path': 'orbit-agent-linux-x86_64', 'sha256': '3' * 64},
    'executor-linux-x86_64': {'path': 'orbit-executor-linux-x86_64', 'sha256': '4' * 64}}}


class Machine:
    """A checkout with its pin and an empty delivery folder, a home for the cache, and a shell that records each call."""

    def __init__(self, directory, source_commit, dirty=''):
        self.root = Path(directory)
        self.calls = []
        self.builds = 0
        self.source_commit = source_commit
        self.dirty = dirty
        (self.root / 'checkout/apps/gateway/resources/agent').mkdir(parents=True)
        (self.root / 'checkout/apps/gateway/resources/agent/frozen-manifest.json').write_text(json.dumps(PIN))
        (self.root / 'checkout/apps/agent/delivery').mkdir(parents=True)
        (self.root / 'checkout/apps/agent/source-paths.json').write_text('["crates", "Cargo.lock"]')
        (self.root / 'home').mkdir()

    def must(self, argv, what, timeout=120):
        self.calls.append(list(argv))
        if argv[0].endswith('scripts/source-commit'):
            return completed(0, self.source_commit + '\n')
        if argv[:3] == ['git', '-C', str(self.root / 'checkout')]:
            return completed(0, self.dirty)
        return completed(0, '')

    def run(self, argv, **kwargs):
        self.calls.append(list(argv))
        self.builds += 1
        out = Path(argv[1])
        out.mkdir(parents=True)
        (out / 'manifest.json').write_text(json.dumps(BUILT))
        return completed(0, '')

    def patches(self):
        checkout = self.root / 'checkout'
        return [patch.multiple(fleet_module, CHECKOUT=checkout, AGENT_SOURCE=checkout / 'apps/agent',
                               AGENT_PIN=checkout / 'apps/gateway/resources/agent/frozen-manifest.json',
                               AGENT_DELIVERY=checkout / 'apps/agent/delivery/manifest.json', outer_home=lambda: str(self.root / 'home')),
                patch.object(fleet_module.Fleet, 'must', side_effect=self.must),
                patch.object(fleet_module.subprocess, 'run', side_effect=self.run),
                patch.object(fleet_module, 'rust_toolchain', lambda: self.calls.append(['rust_toolchain']))]


class CandidateDeliveryTest(unittest.TestCase):

    def machine(self, source_commit, dirty=''):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        machine = Machine(directory.name, source_commit, dirty)
        for patcher in machine.patches():
            patcher.start()
            self.addCleanup(patcher.stop)
        return machine

    def test_the_pinned_agent_source_runs_the_pin_and_builds_nothing(self):
        machine = self.machine(PINNED)
        self.assertEqual(fleet_module.candidate_delivery(build=True), (PIN, None))
        self.assertEqual(machine.builds, 0)

    def test_a_changed_agent_source_is_built_once_and_then_read_from_the_cache_of_its_commit(self):
        machine = self.machine(CHANGED)
        manifest, folder = fleet_module.candidate_delivery(build=True)
        again = fleet_module.candidate_delivery(build=True)
        self.assertEqual((manifest, folder), (BUILT, machine.root / 'home/.cache/orbit-proof/agent' / CHANGED))
        self.assertEqual(again, (manifest, folder))
        self.assertEqual(machine.builds, 1)
        build = [call for call in machine.calls if call[0].endswith('scripts/build-delivery')][0]
        self.assertEqual(build[2:], ['--commit', CHANGED])

    def test_a_batch_never_builds_and_names_the_missing_commit(self):
        machine = self.machine(CHANGED)
        with self.assertRaises(fleet_module.FleetError) as caught:
            fleet_module.candidate_delivery()
        self.assertIn(CHANGED, str(caught.exception))
        self.assertEqual(machine.builds, 0)

    def test_uncommitted_agent_source_is_refused_before_any_build(self):
        machine = self.machine(CHANGED, dirty=' M apps/agent/crates/executor/src/bus.rs\n')
        with self.assertRaises(fleet_module.FleetError) as caught:
            fleet_module.candidate_delivery(build=True)
        self.assertIn('uncommitted', str(caught.exception))
        self.assertEqual(machine.builds, 0)

    def test_a_build_is_given_to_every_node_by_a_local_url_and_named_in_the_gateway_delivery(self):
        machine = self.machine(CHANGED)
        built, folder = fleet_module.candidate_delivery(build=True)
        candidate, changed = fleet_module.place_delivery(built, folder, ['nested-gateway', 'nested-app-dev'])
        self.assertTrue(changed)
        self.assertEqual(candidate['artifacts']['executor-linux-x86_64']['url'], 'file:///var/cache/orbit-proof/agent/orbit-executor-linux-x86_64')
        self.assertEqual(candidate['artifacts']['executor-linux-x86_64']['sha256'], '4' * 64)
        self.assertEqual(candidate['artifacts']['executor-linux-x86_64']['path'], '/var/cache/orbit-proof/agent/orbit-executor-linux-x86_64')
        pushes = [call[-1] for call in machine.calls if call[:3] == ['incus', 'file', 'push']]
        self.assertEqual(sorted(pushes), sorted(f'{guest}/var/cache/orbit-proof/agent/{name}' for guest in ('nested-gateway', 'nested-app-dev')
                                                for name in ('orbit-agent-linux-x86_64', 'orbit-executor-linux-x86_64')))
        self.assertEqual(json.loads(fleet_module.AGENT_DELIVERY.read_text()), candidate)
        self.assertEqual(fleet_module.place_delivery(built, folder, ['nested-gateway'])[1], False)

    def test_the_pin_goes_back_into_the_gateway_delivery_after_a_build(self):
        machine = self.machine(CHANGED)
        built, folder = fleet_module.candidate_delivery(build=True)
        fleet_module.place_delivery(built, folder, ['nested-gateway'])
        machine.source_commit = PINNED
        pin, none = fleet_module.candidate_delivery()
        candidate, changed = fleet_module.place_delivery(pin, none, ['nested-gateway'])
        self.assertEqual((candidate, changed), (PIN, True))
        self.assertEqual(json.loads(fleet_module.AGENT_DELIVERY.read_text()), PIN)


class BuildCommandTest(unittest.TestCase):

    def test_the_build_line_names_the_commit_and_its_source(self):
        with patch.object(fleet_module, 'candidate_delivery', return_value=(BUILT, Path('/cache') / CHANGED)):
            with patch('builtins.print') as printed:
                self.assertEqual(runner_module.main(['build']), 0)
        self.assertEqual(json.loads(printed.call_args.args[0]), {'build': 'ok', 'agent': {'commit': CHANGED, 'version': '0.57.0', 'source': 'build'}})

    def test_a_failed_build_is_one_failed_line(self):
        with patch.object(fleet_module, 'candidate_delivery', side_effect=fleet_module.FleetError('cannot build the agent source')):
            with patch('builtins.print') as printed:
                self.assertEqual(runner_module.main(['build']), 1)
        self.assertEqual(json.loads(printed.call_args.args[0])['build'], 'failed')


if __name__ == '__main__':
    unittest.main()
