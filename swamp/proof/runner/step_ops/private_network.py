"""A private network between two inner nodes, as WireGuard gives real ones."""
import subprocess

import fleet as fleet_module
import registry
import steps

NETWORK = 'oe-private'
# The agent's default WireGuard interface: its name prefix.
INTERFACE = 'orbit'


class Teardown:
    """Removes the interfaces, then the network, once the case ends."""

    def __init__(self, fleet, nodes):
        self.fleet = fleet
        self.nodes = nodes

    def finish(self, timeout):
        guests = [self.fleet.nodes[node]['instance'] for node in self.nodes]
        failed = [error for error in (
            *(incus(self.fleet, 'config', 'device', 'remove', guest, INTERFACE, timeout=timeout) for guest in guests),
            incus(self.fleet, 'network', 'delete', NETWORK, timeout=timeout),
        ) if error and 'not found' not in error and "doesn't exist" not in error]
        if failed:
            raise fleet_module.FleetError(f'remove the private network: {"; ".join(failed)}')


def incus(fleet, *args, timeout=30):
    """Runs one `incus` command beside the inner guests. Answers its error, or None."""
    done = subprocess.run(fleet._incus_cmd(*args), capture_output=True, text=True, timeout=timeout,
                          stdin=subprocess.DEVNULL)
    return (done.stderr.strip()[-240:] or f'exit {done.returncode}') if done.returncode else None


@registry.step('private_network', ('setup',), {'nodes'}, lock='global')
def private_network(run, args):
    """Give two inner nodes an `orbit` interface that holds the address each registered, and route between them over it.

    The guests share one LAN and register their LAN addresses as `wireguard_ip`, so no interface is private: what a node
    serves only there, such as the `mail-dev` role's SMTP, finds no address to bind, and its firewall drops the visitors
    that come over the LAN. The network goes at the case's cleanup. A case that enrolls a VPN hub makes that interface
    itself.
    """
    nodes = list(args['nodes'])
    if len(nodes) != 2:
        return ['private_network: name two nodes']
    run.fleet.refuse_write('a private network')
    run.background.append(Teardown(run.fleet, nodes))
    error = incus(run.fleet, 'network', 'create', NETWORK, 'ipv4.address=none', 'ipv6.address=none')
    if error:
        raise steps.Infra(f'create the private network: {error}')
    for node, peer in (nodes, nodes[::-1]):
        guest, own, other = run.fleet.nodes[node]['instance'], run.fleet.nodes[node]['ip'], run.fleet.nodes[peer]['ip']
        error = incus(run.fleet, 'config', 'device', 'add', guest, INTERFACE, 'nic',
                      f'network={NETWORK}', f'name={INTERFACE}')
        if error:
            raise steps.Infra(f'{node}: attach the private network: {error}')
        done = run.fleet.sh(node, f'ip addr add {own}/32 dev {INTERFACE} && ip link set {INTERFACE} up && '
                                  f'ip route replace {other}/32 dev {INTERFACE} src {own}')
        if done.returncode:
            raise steps.Infra(f'{node}: address the private network: {done.stderr.strip()[-240:]}')
    return []
