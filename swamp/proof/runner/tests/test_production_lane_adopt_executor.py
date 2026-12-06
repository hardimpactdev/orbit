"""The production fixture on an app-prod whose converge already enrolled an executor (every managed Linux Node runs the host family)
adopts it, as the clone fixture adopts a bus: it checks that the executor is the fleet's own, keeps its settings aside, and its cleanup
puts them back without removing the executor. An app-prod without an executor still gets the fixture's own; a partial or foreign one is
refused by name."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
import clone_lifecycle  # noqa: E402
from clone_lifecycle import EXECUTOR_BATCH, ProofFailure  # noqa: E402
from process_control import ProductionLane  # noqa: E402

PROD_ID = 4
KEYS = 'key-one\nkey-two\n'
BUS = json.dumps({'url': 'nats://10.45.0.1:4222'})
ENROLLED = set(ProductionLane.PROD_ENROLLED)
ADVERTISED = {'actions': ['proof.noop', 'systemd.unit.ensure', 'systemd.unit.read', 'systemd.unit.restart'], 'features': []}


class OldInstall(Exception):
    """Raised where the fixture would start installing its own executor on app-prod."""


def lane(present=ENROLLED, bus_adopted=True, node_files=None, firewall='Rule added'):
    """A production lane on a scripted nested fleet; every guest command is recorded and none runs."""
    found = object.__new__(ProductionLane)
    found.node, found.node_id, found.prefix, found.gateway_address = 'app-dev', 3, 'proof-x', '10.45.0.1'
    found.installed, found.closed, found.adopted = True, False, bus_adopted
    found.taken, found.records, found.commands, found.writes = [], {}, [], {}
    found.prod_installed = found.prod_firewall = found.prod_adopted = False
    found.processes, found.schedules, found.project = {}, {}, None
    files = {'gateway.pub': KEYS, 'node': str(PROD_ID), 'nats.json': BUS, **(node_files or {})}

    class Fleet:
        nodes = {'app-prod': {'node_id': PROD_ID}}
        executor = {'file': '/tmp/orbit-executor', 'sha256': 'abc'}

    found.run = type('Run', (), {'fleet': Fleet})()

    def guest(node, *argv, stdin=None, timeout=45):
        found.commands.append((node, argv))
        text = ' '.join(map(str, argv))
        if 'echo user:orbit-executor-relay' in text:
            return '\n'.join(sorted(present))
        if argv[:1] == ('useradd',):
            raise OldInstall()
        if argv[:1] == ('cat',):
            return files[str(argv[1]).rsplit('/', 1)[1]].strip()
        if argv[:2] == ('ufw', 'allow'):
            return firewall
        return ''

    found.guest = guest
    found.systemctl = lambda node, *args: guest(node, 'systemctl', *args)
    found.put = lambda node, path, text: found.writes.__setitem__((node, path), text)
    found.db = lambda sql: [{'role': 'app-prod'}]
    found.executor_digests = lambda node: ['abc', 'abc']
    found.record = lambda name, value: found.records.__setitem__(name, value)
    found.uninstall = lambda: [found.give_back_executor(node) for node in list(found.taken)]

    def helper(name, *args):
        if name == 'capabilities':
            return ADVERTISED
        return {'executor_keys': KEYS, 'executor_bus': BUS, 'executor_guard': 'table inet orbit_bus_guard {}', 'executor_unit': '[Unit]'}

    found.helper = helper
    return found


def scripts(found, node=None):
    return [' '.join(map(str, argv)) for at, argv in found.commands if node is None or at == node]


class ProductionLaneAdoptExecutorTest(unittest.TestCase):
    def setUp(self):
        self.wait_for = clone_lifecycle.wait_for
        clone_lifecycle.wait_for = lambda probe, message, *args: probe() or clone_lifecycle.require(False, message)

    def tearDown(self):
        clone_lifecycle.wait_for = self.wait_for

    def test_an_app_prod_without_an_executor_gets_the_fixtures_own(self):
        found = lane(present=set())
        with self.assertRaises(OldInstall):
            found.prod_executor()
        self.assertFalse(found.prod_adopted)
        self.assertTrue(found.prod_installed)

    def test_the_fleets_own_executor_on_an_adopted_bus_is_adopted(self):
        found = lane()
        found.prod_executor()
        self.assertTrue(found.prod_adopted)
        self.assertFalse(found.prod_installed, 'the fixture installed nothing of its own')
        self.assertEqual(found.taken, ['app-prod'])
        written = scripts(found)
        for absent in ('useradd', 'ufw allow', 'install -d /etc/orbit/executor'):
            self.assertFalse(any(absent in script for script in written), f'an adopted executor gets no {absent}')
        self.assertTrue(any('cp -a /etc/orbit/executor' in script and EXECUTOR_BATCH in script for script in scripts(found, 'app-prod')),
                        'the executor settings are kept aside')
        self.assertEqual(set(found.writes), {('app-prod', '/etc/orbit/executor/enabled')}, 'only the families change')
        self.assertTrue(found.writes[('app-prod', '/etc/orbit/executor/enabled')].startswith('host\nprocess\n'))
        self.assertIn('systemctl restart orbit-executor.service', scripts(found, 'app-prod'))
        self.assertTrue(found.records['prod-executor']['adopted'])

    def test_the_fleets_own_executor_joins_the_fixtures_bus_on_a_fleet_without_one(self):
        found = lane(bus_adopted=False)
        found.prod_executor()
        self.assertTrue(found.prod_adopted and found.prod_firewall)
        self.assertEqual({path.rsplit('/', 1)[1] for _node, path in found.writes},
                         {'gateway.pub', 'nats.json', 'bus-guard.nft', 'enabled'})
        taken = next(script for script in scripts(found, 'app-prod') if 'cp -a /etc/orbit/executor' in script)
        self.assertIn('test ! -e /etc/orbit/executor/nats.json', taken, 'it must not be on a bus yet')

    def test_a_partial_executor_is_refused_by_name(self):
        for present in ({'path:/var/lib/orbit/executor'}, ENROLLED - {'user:orbit-executor-relay'}):
            with self.subTest(present=sorted(present)):
                found = lane(present=present)
                with self.assertRaisesRegex(ProofFailure, r'only part of an executor'):
                    found.prod_executor()
                self.assertFalse(found.prod_adopted or found.prod_installed)
                self.assertEqual(found.taken, [])
                self.assertEqual(found.writes, {}, 'nothing is written')

    def test_a_foreign_executor_is_refused(self):
        with self.assertRaisesRegex(ProofFailure, r'names Node 9, not 4'):
            lane(node_files={'node': '9'}).prod_executor()
        with self.assertRaisesRegex(ProofFailure, r'mismatched keys'):
            lane(node_files={'gateway.pub': 'another-key\n'}).prod_executor()
        with self.assertRaisesRegex(ProofFailure, r"bus nats://elsewhere:4222 is not the Gateway's"):
            lane(node_files={'nats.json': json.dumps({'url': 'nats://elsewhere:4222'})}).prod_executor()
        found = lane()
        found.executor_digests = lambda node: clone_lifecycle.require(False, f"{node}: the installed and running executor are not the batch setup's")
        with self.assertRaisesRegex(ProofFailure, r"not the batch setup's"):
            found.prod_executor()
        self.assertFalse(found.prod_adopted)

    def test_cleanup_of_an_adopted_executor_gives_back_its_settings_and_removes_nothing(self):
        for bus_adopted in (True, False):
            with self.subTest(bus_adopted=bus_adopted):
                found = lane(bus_adopted=bus_adopted)
                found.prod_executor()
                found.commands.clear()
                found.cleanup()
                written = scripts(found)
                for absent in ('userdel', 'rm -rf /etc/orbit/executor /var/lib', '/usr/local/libexec/orbit-executor'):
                    self.assertFalse(any(absent in script for script in written), f'cleanup of an adopted executor runs no {absent}')
                self.assertTrue(any('cp -a "$1/executor" /etc/orbit/executor' in script for script in scripts(found, 'app-prod')))
                self.assertEqual(found.taken, [])
                self.assertEqual(any('ufw --force delete' in script for script in written), not bus_adopted,
                                 'only a NATS rule the fixture added goes')
                self.assertEqual(any('nft delete table' in script for script in written), not bus_adopted,
                                 "only the fixture's own bus guard goes")


if __name__ == '__main__':
    unittest.main()
