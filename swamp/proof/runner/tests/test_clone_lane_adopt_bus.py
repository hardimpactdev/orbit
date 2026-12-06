"""The clone fixture on a fleet that already runs the bus (a migration clone) adopts it: it checks the fleet's NATS server, engine and
executor keys, adds only the lane's engine kinds, and its cleanup puts back only the .env and the executor settings. A fleet without a
bus (a CI proof-pool fleet) still gets the fixture's own; a fleet with only part of one is refused by name."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
import clone_lifecycle  # noqa: E402
from clone_lifecycle import BUS_KEYS, BUS_PATHS, CloneLane, ProofFailure  # noqa: E402
from route_lifecycle import RouteLane  # noqa: E402

KEYS = 'key-one\nkey-two\n'
BUS = json.dumps({'url': 'nats://10.45.0.1:4222'})
EVERYTHING = {'user:nats', *(f'env:{key}' for key in BUS_KEYS), *(f'path:{path}' for path in BUS_PATHS)}


class OldInstall(Exception):
    """Raised where the fixture would start installing its own bus."""


def lane(kind=CloneLane, bus=EVERYTHING, kinds='firewall.allow,firewall.deny', keys=KEYS, units='active', node_files=None):
    """A lane on a scripted nested fleet; every guest command is recorded and none runs."""
    found = object.__new__(kind)
    found.gateway_app = '/home/orbit/orbit/apps/gateway'
    found.node, found.node_id = 'app-dev', 3
    found.installed = found.adopted = found.closed = False
    found.taken, found.firewall_added, found.capability, found.dns = [], False, None, None
    found.commands, found.php = [], []
    files = {'gateway.pub': KEYS, 'node': '3', 'nats.json': BUS, **(node_files or {})}

    def guest(node, *argv, stdin=None, timeout=45):
        found.commands.append((node, argv))
        text = ' '.join(map(str, argv))
        if 'getent passwd nats >/dev/null; then echo user:nats' in text:
            return '\n'.join(sorted(bus))
        if 'getent passwd "$user"' in text:
            raise OldInstall()
        if 'systemctl is-active' in text:
            return units
        if "printf 'state=" in text:
            return f'state=absent\ndestroy=0\nlines=1\nkinds={kinds}'
        if argv[:1] == ('cat',):
            name = str(argv[1]).rsplit('/', 1)[1]
            return '1' if node == 'gateway' and name == 'node' else files[name].strip()
        if argv[:1] == ('sha256sum',):
            return 'abc  /usr/local/bin/nats-server'
        if str(argv[0]).endswith('nats-server'):
            return 'nats-server: v2.12.0'
        return ''

    found.guest = guest
    found.systemctl = lambda node, *args: guest(node, 'systemctl', *args)
    found.gateway_php = lambda *args, **kwargs: found.php.append(args)
    found.executor_digests = lambda node: ['digest', 'digest']
    found.helper = lambda *args: {'routes': sorted(set(kinds.split(',')) | set(found.KINDS)), 'executor_keys': keys, 'executor_bus': BUS}
    return found


def scripts(found):
    return [' '.join(map(str, argv)) for _node, argv in found.commands]


class CloneLaneAdoptBusTest(unittest.TestCase):
    def test_a_fleet_without_a_bus_gets_the_fixtures_own(self):
        found = lane(bus=set())
        with self.assertRaises(OldInstall):
            found.install()
        self.assertFalse(found.adopted)

    def test_a_fleet_with_part_of_a_bus_is_refused_by_name(self):
        found = lane(bus={'user:nats', 'env:NATS_SEED'})
        with self.assertRaisesRegex(ProofFailure, r'only part of a bus.*lacks .*path:/usr/local/bin/nats-server'):
            found.install()
        self.assertFalse(found.installed)
        self.assertFalse(any('install -d' in script for script in scripts(found)), 'nothing is written')

    def test_a_running_bus_is_adopted_and_only_the_lanes_kinds_are_added(self):
        found = lane()
        found.install()
        self.assertTrue(found.adopted and found.installed)
        self.assertEqual(found.kinds_added, ['instance.create', 'instance.destroy'])
        rewrite = next(argv for _node, argv in found.commands if any("grep -vE '^ORBIT_ENGINE_KINDS='" in str(word) for word in argv))
        self.assertEqual(rewrite[-1], 'firewall.allow,firewall.deny,instance.create,instance.destroy')
        self.assertIn(('config:clear',), found.php)
        written = scripts(found)
        for absent in ('useradd', 'ufw allow', 'orbit:engine-setup', 'nats.conf'):
            self.assertFalse(any(absent in script for script in written), f'an adopted bus gets no {absent}')
        taken = next(script for script in written if 'cp -a /etc/orbit/executor' in script)
        self.assertNotIn('nats.json', taken, 'an adopted executor is already on the bus')
        self.assertEqual(found.taken, ['app-dev'])
        self.assertTrue(found.nats_identity['adopted'])

    def test_an_executor_that_also_trusts_the_proof_key_is_adopted(self):
        # The batch setup pins the proof key's public half beside the Gateway's own keys.
        found = lane(node_files={'gateway.pub': KEYS + 'proof-key\n'})
        found.install()
        self.assertTrue(found.adopted)

    def test_kinds_the_fleet_already_routes_are_not_written_again(self):
        found = lane(kinds='firewall.allow,instance.create,instance.destroy')
        found.install()
        self.assertEqual(found.kinds_added, [])
        self.assertFalse(any("grep -vE '^ORBIT_ENGINE_KINDS='" in script for script in scripts(found)))
        self.assertNotIn(('config:clear',), found.php)

    def test_an_inactive_unit_or_mismatched_keys_are_refused(self):
        with self.assertRaisesRegex(ProofFailure, r'nats-server.service is inactive'):
            lane(units='inactive').install()
        with self.assertRaisesRegex(ProofFailure, r'lacks 1 of .*mismatched keys'):
            lane(keys='key-one\nanother-key\n').install()
        with self.assertRaisesRegex(ProofFailure, r'does not name Node 3'):
            lane(node_files={'node': '9'}).install()
        with self.assertRaisesRegex(ProofFailure, r"bus nats://elsewhere:4222 is not the Gateway's"):
            lane(node_files={'nats.json': json.dumps({'url': 'nats://elsewhere:4222'})}).install()

    def test_cleanup_of_an_adopted_bus_puts_back_only_the_env_and_the_executor(self):
        found = lane()
        found.install()
        found.commands.clear()
        found.uninstall()
        written = scripts(found)
        self.assertTrue(any('cat "$1/gateway-env" > "$2/.env"' in script for script in written))
        for absent in ('userdel', 'nft delete', '/etc/nats', 'nats-server.service', 'ufw'):
            self.assertFalse(any(absent in script for script in written), f'cleanup of an adopted bus touches no {absent}')
        self.assertTrue(any('cp -a "$1/executor" /etc/orbit/executor' in script for script in written), 'the executor settings go back')
        self.assertEqual(found.taken, [])

    def test_the_route_lane_checks_the_vpn_node_executor_instead_of_rewriting_it(self):
        found = lane(RouteLane)
        found.set_dns = lambda enabled, host=True: None
        found.install()
        self.assertEqual(found.taken, ['app-dev', 'gateway'])
        self.assertFalse(any(argv[:1] == ('sh',) and 'cat > "$1"' in ' '.join(map(str, argv)) and node == 'gateway'
                             for node, argv in found.commands), 'nothing is written into the VPN Node executor')
        self.assertIn('route.destroy', found.kinds_added)


if __name__ == '__main__':
    unittest.main()
