"""Clone fixtures for the Slice 5 contracts."""

import json
import shlex
import time

import fleet as fleet_module
import registry
import steps


@registry.step('agent_state', ('setup', 'act', 'expect'), {'on', 'state'}, lock='global', names_node=True)
def agent_state(run, args):
    """Change the guest service and wait for the corresponding API presence state."""
    node, state = args['on'], args['state']
    verb = {'online': 'start', 'offline': 'stop'}[state]
    command = f'systemctl {verb} orbit-agent.service'
    done = run.fleet.sh(node, command)
    if done.returncode:
        return [f'{node}: {command} exited {done.returncode}']
    if state == 'offline':
        run.background.append(fleet_module.Background(run.fleet, node, 'systemctl start orbit-agent.service'))
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        reply = run.fleet.api({'path': f'/api/v1/nodes/{node}'}, timeout=5)
        seen = fleet_module.dot_at(reply.get('body'), 'data.agent.state')
        if reply['status'] == 200 and seen == state:
            return []
        time.sleep(0.5)
    return [f'{node}: expected agent.state {state}; last state was {seen}']


@registry.step('pause_agent', ('setup',), {'on'}, lock='global', names_node=True)
def pause_agent(run, args):
    """Keep a clone agent's next receipt outstanding while the Gateway accepts cancellation."""
    if not getattr(run.fleet, 'slice5_clone', False):
        raise steps.Infra('pause_agent requires the disposable slice5 runner')
    node = args['on']
    kill = 'systemctl kill --kill-whom=main orbit-agent.service'
    done = run.fleet.sh(node, kill + ' --signal=STOP')
    if done.returncode:
        return [f'{node}: could not pause agent']
    run.background.append(fleet_module.Background(run.fleet, node, kill + ' --signal=CONT'))
    return []


# Linux nf_tables delete-table transaction. This injects out-of-band drift on one
# clone guest without changing the product's stored rule or using an external CLI.
DELETE_TABLE = r'''
import os, socket, struct

def frame(kind, flags, seq, payload):
    return struct.pack('=IHHII', 16 + len(payload), kind, flags, seq, 0) + payload

name = b'orbit_firewall\0'
attr = struct.pack('=HH', 4 + len(name), 1) + name + bytes(-len(name) % 4)
batch_header = struct.pack('!BBH', 0, 0, 10)
batch = (frame(16, 1, 1, batch_header) +
         frame((10 << 8) | 2, 5, 2, bytes((1, 0, 0, 0)) + attr) +
         frame(17, 1, 3, batch_header))
with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 12) as netlink:
    netlink.settimeout(4)
    netlink.bind((0, 0))
    netlink.sendto(batch, (0, 0))
    while True:
        reply = netlink.recv(4096)
        length, kind, _, seq, _ = struct.unpack_from('=IHHII', reply)
        if length >= 20 and kind == 2:
            error, = struct.unpack_from('=i', reply, 16)
            if error:
                raise OSError(-error, os.strerror(-error))
            if seq == 2:
                break
'''


@registry.step('firewall_drift', ('setup',), {'on'}, lock='global', names_node=True)
def firewall_drift(run, args):
    if not getattr(run.fleet, 'slice5_clone', False):
        raise steps.Infra('firewall_drift requires the disposable slice5 runner')
    done = run.fleet.sh(args['on'], shlex.join(['python3', '-c', DELETE_TABLE]), timeout=10)
    if done.returncode:
        return [f'{args["on"]}: delete proof firewall table via netlink: {done.stderr.strip()[-240:]}']
    return []


@registry.step('reverb_projection', ('setup', 'expect'), {'on', 'app_id', 'key'}, {'as', 'previous'},
               lock='read', names_node=True, binds=lambda args: (args['as'],) if args.get('as') else ())
def reverb_projection(run, args):
    """Read only public credential fields from the projected registry and compare the Reverb start time."""
    node = args['on']
    script = r'''
import ctypes, json, os, select, sys, time

directory = b'/var/lib/orbit/reverb'
libc = ctypes.CDLL(None, use_errno=True)
fd = libc.inotify_init1(os.O_CLOEXEC)
if fd < 0 or libc.inotify_add_watch(fd, directory, 0x80) < 0:  # IN_MOVED_TO
    sys.exit(2)
deadline = time.monotonic() + 15
while True:
    try:
        with open(os.fsdecode(directory) + '/apps.json') as file:
            registry = json.load(file)
        if any(app['app_id'] == sys.argv[1] and app['key'] == sys.argv[2] for app in registry['apps']):
            sys.exit(0)
    except FileNotFoundError:
        pass
    ready, _, _ = select.select([fd], [], [], max(0, deadline - time.monotonic()))
    if not ready:
        sys.exit(1)
    os.read(fd, 4096)
'''
    done = run.fleet.sh(node, shlex.join(['python3', '-c', script, args['app_id'], args['key']]))
    if done.returncode:
        return [f'{node}: Reverb projection lacks the expected app ID and key']
    container = run.fleet.sh(node, "docker inspect --format '{{.Id}} {{.State.StartedAt}} {{.State.Running}}' orbit-websocket")
    identifier = container.stdout.strip()
    if container.returncode or not identifier.endswith(' true'):
        return [f'{node}: the Reverb container is not running']
    if args.get('previous') and identifier != args['previous']:
        return [f'{node}: Reverb restarted during credential rotation']
    if args.get('as'):
        run.names[args['as']] = identifier
    run.evidence_text(f'reverb-{len(run.log)}.json', json.dumps({'app_id': args['app_id'], 'container': identifier}))
    return []


@registry.step('caddy_fleet_ca', ('expect',), {'on'}, lock='read', names_node=True)
def caddy_fleet_ca(run, args):
    """Verify the root certificate Caddy serves from the authority loaded on its admin socket."""
    import hashlib
    import ssl

    node = args['on']
    public = run.fleet.api({'path': '/api/v1/ca/root'})
    certificate = public.get('text')
    config = run.fleet.sh(node, 'curl -fsS --unix-socket /run/orbit-caddy/admin.sock http://localhost/config/apps/pki/certificate_authorities/')
    root_file = '/var/lib/orbit/caddy/orbit-ca/root.crt'
    if public['status'] != 200 or not certificate or config.returncode:
        return [f'{node}: Fleet Root CA or managed Caddy admin API is unavailable']
    authorities = json.loads(config.stdout)
    if not any((authority.get('root') or {}).get('certificate') == root_file for authority in authorities.values()):
        return [f'{node}: the Caddy admin configuration does not reference the Fleet Root CA']
    guest = run.fleet.sh(node, f'cat {root_file}')
    if guest.returncode or ssl.PEM_cert_to_DER_cert(guest.stdout) != ssl.PEM_cert_to_DER_cert(certificate):
        return [f'{node}: Caddy uses a different root certificate']
    digest = hashlib.sha256(ssl.PEM_cert_to_DER_cert(certificate)).hexdigest()
    run.evidence_text('caddy-fleet-root.json', json.dumps({'node': node, 'sha256': digest}))
    return []
