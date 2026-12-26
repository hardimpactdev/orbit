"""Clone fixtures for the Slice 5 contracts."""

import json
import re
import shlex
import subprocess
import time
from datetime import datetime
from pathlib import Path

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


@registry.step('agent_observation', ('setup',), {'on', 'after'}, lock='read', names_node=True)
def agent_observation(run, args):
    """Wait for the read-only Gateway view to reflect a completed fixture change."""
    node = args['on']
    after = datetime.fromisoformat(args['after'])
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        reply = run.fleet.api({'path': f'/api/v1/nodes/{node}'}, timeout=5)
        seen = fleet_module.dot_at(reply.get('body'), 'data.drift.observed_at')
        if seen and datetime.fromisoformat(seen) > after:
            return []
        time.sleep(0.5)
    return [f'{node}: no fresh observation after the fixture change']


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
    done = run.fleet.sh(node, shlex.join(['python3', '-c', script, args['app_id'], args['key']]), read=True)
    if done.returncode:
        return [f'{node}: Reverb projection lacks the expected app ID and key']
    container = run.fleet.sh(node, "docker inspect --format '{{.Id}} {{.State.StartedAt}} {{.State.Running}}' orbit-websocket",
                             read=True)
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
    config = run.fleet.sh(node, 'curl -fsS --unix-socket /run/orbit-caddy/admin.sock http://localhost/config/apps/pki/certificate_authorities/',
                          read=True)
    root_file = '/var/lib/orbit/caddy/orbit-ca/root.crt'
    if public['status'] != 200 or not certificate or config.returncode:
        return [f'{node}: Fleet Root CA or managed Caddy admin API is unavailable']
    authorities = json.loads(config.stdout)
    if not any((authority.get('root') or {}).get('certificate') == root_file for authority in authorities.values()):
        return [f'{node}: the Caddy admin configuration does not reference the Fleet Root CA']
    guest = run.fleet.sh(node, f'cat {root_file}', read=True)
    if guest.returncode or ssl.PEM_cert_to_DER_cert(guest.stdout) != ssl.PEM_cert_to_DER_cert(certificate):
        return [f'{node}: Caddy uses a different root certificate']
    digest = hashlib.sha256(ssl.PEM_cert_to_DER_cert(certificate)).hexdigest()
    run.evidence_text('caddy-fleet-root.json', json.dumps({'node': node, 'sha256': digest}))
    return []


# A release that knows the current records, or the Hub refuses it before the switch, and that never becomes healthy. A Hub
# finds out what a binary knows from the migration names in it (`db::hub_names::MIGRATION`).
UNHEALTHY = '''#!/bin/sh
# 2026_12_26_120000_hub_release_names
if [ "${1:-}" = "nats-config" ]; then exec /run/s5-gateway-build "$@"; fi
exit 1
'''


@registry.step('managed_gateway', ('setup',), {'as'}, {'candidate'}, lock='global',
               binds=lambda args: (args['as'],))
def managed_gateway(run, args):
    """Use a commit-stamped build of the proof runtime as the managed previous release."""
    if not getattr(run.fleet, 'slice5_clone', False):
        raise steps.Infra('managed_gateway requires the disposable slice5 runner')
    source = Path('/home/agent/s5-gateway-build')
    version_file = Path('/srv/orbit-runtime/current/VERSION')
    commit = version_file.read_text().splitlines()[0].removeprefix('commit=')
    if not source.is_file() or not re.fullmatch(r'[a-f0-9]{40}', commit):
        return ['prepare /home/agent/s5-gateway-build from the running clone runtime commit']
    staged = subprocess.run(run.fleet._incus_cmd('file', 'push', str(source), 'gateway/run/s5-gateway-build'),
                            capture_output=True, text=True, timeout=60)
    if staged.returncode:
        return ['could not stage the commit-stamped binary inside the clone Gateway']
    candidate = args.get('candidate', '')
    if candidate:
        if not re.fullmatch(r'[a-f0-9]{40}', candidate):
            raise steps.Infra('candidate requires a full commit SHA')
        staged = subprocess.run(
            run.fleet._incus_cmd('file', 'push', '/home/agent/s5-gateway-candidate', 'gateway/run/s5-gateway-candidate'),
            capture_output=True, text=True, timeout=60)
        if staged.returncode:
            return ['prepare /home/agent/s5-gateway-candidate with the requested candidate build stamp']
    script = r'''
import hashlib, json, os, shutil, subprocess, sys
from pathlib import Path

commit, candidate, unhealthy_release = sys.argv[1:]
root = Path('/opt/orbit-hub')
binary = root / commit[:12] / 'bin/orbit-hub'
binary.parent.mkdir(parents=True)
shutil.copyfile('/run/s5-gateway-build', binary)
binary.chmod(0o755)
with binary.open('rb') as file:
    digest = hashlib.file_digest(file, 'sha256').hexdigest()
(binary.parent.parent / 'release.json').write_text(json.dumps({'commit': commit, 'sha256': digest}))
(root / 'current').symlink_to(commit[:12])
unhealthy = Path('/run/s5-gateway-unhealthy')
unhealthy.write_text(unhealthy_release)
unhealthy.chmod(0o755)
for sha, artifact, valid_digest in (
    ('a' * 40, '/bin/false', False),
    ('b' * 40, str(unhealthy), True),
    (candidate, '/run/s5-gateway-candidate', True),
):
    if not sha:
        continue
    directory = root / 'artifacts' / sha
    directory.mkdir(parents=True)
    shutil.copyfile(artifact, directory / 'orbit-hub')
    with (directory / 'orbit-hub').open('rb') as file:
        candidate_digest = hashlib.file_digest(file, 'sha256').hexdigest()
    (directory / 'sha256').write_text((candidate_digest if valid_digest else '0' * 64) + '\n')
dropin = Path('/etc/systemd/system/orbit-hub.service.d/99-slice5-managed.conf')
dropin.parent.mkdir(exist_ok=True)
dropin.write_text('[Service]\nUser=root\nReadWritePaths=/opt/orbit-hub\n'
                  'ExecStart=\nExecStart=/opt/orbit-hub/current/bin/orbit-hub\n')
subprocess.run(['systemctl', 'daemon-reload'], check=True)
subprocess.run(['systemctl', 'restart', 'orbit-hub.service'], check=True)
'''
    done = run.fleet.sh('gateway', shlex.join(['python3', '-c', script, commit, candidate, UNHEALTHY]), timeout=60)
    if done.returncode:
        return [f'could not start managed Gateway fixture: {done.stderr.strip()[-240:]}']
    ready = run.fleet.wait_gateway_ready()
    if ready['version'] != commit:
        return ['managed Gateway health did not report the proof runtime commit']
    run.names[args['as']] = commit[:12]
    return []


@registry.step('gateway_release_result', ('expect',), {'operation', 'outcome'}, {'code'}, lock='global')
def gateway_release_result(run, args):
    operation, error = run.fleet.follow_operation(args['operation'], seconds=120, gateway_restart=True)
    steps.record_evidence(run, 'gateway-release', {'operation': args['operation']}, operation)
    if error:
        return [error]
    return steps.check_json(operation, [
        {'path': 'status', 'equals': 'succeeded' if args['outcome'] == 'verified' else 'failed'},
        {'path': 'error_code', 'equals': args.get('code')},
        {'path': 'result.outcome', 'equals': args['outcome']},
    ])


TLS_SERVER = r'''
import http.server, os, socket, ssl, sys
from pathlib import Path

root = Path(sys.argv[1])

class Fixture(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (root / 'agent.tar.gz').read_bytes() if self.path == '/agent.tar.gz' else self.headers['Host'].encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

with http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[2])), Fixture) as server:
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(root / 'server.crt', root / 'server.key')
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        address = os.environ['NOTIFY_SOCKET']
        notify.sendto(b'READY=1', '\0' + address[1:] if address.startswith('@') else address)
    server.serve_forever()
'''


def start_tls_fixture(run, node, purpose, port, prepare):
    if not getattr(run.fleet, 'slice5_clone', False):
        raise steps.Infra('TLS fixture requires the disposable slice5 runner')
    directory = f'/run/slice5-{purpose}'
    unit = f'slice5-{purpose}.service'
    options = ['systemd-run', '--quiet', '--collect', '--unit', unit,
               '--property=Type=notify', '--property=TimeoutStartSec=10',
               'python3', directory + '/server.py', directory, str(port)]
    command = f'umask 077; install -d {directory} && cat > {directory}/server.py && cd {directory} && '
    done = run.fleet.sh(node, command + prepare + ' && ' + shlex.join(options), stdin_text=TLS_SERVER, timeout=30)
    run.background.append(fleet_module.Background(
        run.fleet, node, f'systemctl stop {unit}; rm -rf {directory}'))
    if done.returncode:
        raise steps.Infra(f'{node}: could not start the {purpose} TLS fixture: {done.stderr.strip()[-240:]}')
    return directory


@registry.step('clone_vpn_enroll', ('setup',), set(), set(), lock='global')
def clone_vpn_enroll(run, _args):
    """Enroll the disposable app-dev guest as the VPN hub for a routing case."""
    if not getattr(run.fleet, 'slice5_clone', False):
        raise steps.Infra('VPN enrollment requires the disposable slice5 runner')
    # This lab uses the same subnet for the physical guests and the VPN.
    # Keep the existing Gateway and NATS transport on the clone bridge.
    address = run.fleet.nodes['gateway']['ip']
    for node in ('app-dev', 'app-prod'):
        pinned = run.fleet.sh(node, shlex.join(['ip', '-4', 'route', 'replace', f'{address}/32',
                                               'dev', 'eth0', 'scope', 'link']))
        if pinned.returncode:
            return [f'{node}: could not preserve the clone transport route']
    removed = steps.api(run, {
        'method': 'DELETE',
        'path': 'nodes/app-dev',
        'body': {'offline': True, 'force': True},
        'expect': {'status': 202, 'operation': [{'path': 'status', 'equals': 'succeeded'}]},
    })
    if removed:
        return removed
    try:
        run.fleet.enroll_node('app-dev', roles=['vpn'])
    except fleet_module.FleetError as error:
        return [f'clone VPN enrollment: {error}']
    return []


@registry.step('bad_agent_pins', ('setup',), set(), set(), lock='global')
def bad_agent_pins(run, _args):
    node = 'app-dev'
    directory = start_tls_fixture(
        run, node, 'agent-download', 28444,
        "openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc "
        "-subj /CN=Slice5-agent-fixture -addext basicConstraints=critical,CA:TRUE "
        "-addext keyUsage=critical,keyCertSign -days 1 -keyout ca.key -out ca.crt && "
        "openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc "
        "-subj /CN=localhost -addext subjectAltName=IP:127.0.0.1 "
        "-addext extendedKeyUsage=serverAuth -keyout server.key -out server.csr && "
        "openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -set_serial 1 "
        "-days 1 -copy_extensions copy -out server.crt && "
        "install -m 0644 ca.crt /usr/local/share/ca-certificates/slice5-agent-fixture.crt && "
        "update-ca-certificates >/dev/null && cp /bin/false orbit-agent && tar czf agent.tar.gz orbit-agent",
    )
    ready = run.fleet.sh(node, "curl --fail --silent --noproxy '*' https://127.0.0.1:28444/agent.tar.gz -o /dev/null"
                              " && systemctl restart orbit-agent.service")
    if ready.returncode:
        return ['the agent TLS fixture did not serve its artifact from a trusted local certificate']
    digest = run.fleet.sh(node, f'sha256sum {directory}/agent.tar.gz')
    if digest.returncode:
        return ['could not hash the candidate agent archive']
    # Plant the desired pins normally left by a failed update. Starting an update
    # here would perform the swap before this case can observe canary ordering.
    pin = {'url': 'https://127.0.0.1:28444/agent.tar.gz', 'source': 'orbit-agent',
           'sha256': digest.stdout.split()[0]}
    script = r'''
import json, sqlite3, sys
with sqlite3.connect('/var/lib/orbit/hub.db', timeout=10) as connection:
    changed = connection.execute(
        "UPDATE tools SET desired_version = 's5-bad-release', release = ? "
        "WHERE manager = 'agent' AND package = 'orbit-agent' AND node IN ('app-dev', 'app-prod')",
        (json.dumps(json.load(sys.stdin)),),
    )
    assert changed.rowcount == 2, 'expected exactly two core agent Tools'
'''
    done = run.fleet.sh('gateway', shlex.join(['python3', '-c', script]), stdin_text=json.dumps(pin))
    if done.returncode:
        return [f'could not stage the two desired agent pins: {done.stderr.strip()[-240:]}']
    return []


@registry.step('schedule_journal', ('setup',), {'on', 'container', 'unit', 'line'},
               lock='read', names_node=True)
def schedule_journal(run, args):
    """Wait for the manually started Schedule's output using the journal stream."""
    script = r'''
import os, select, subprocess, sys, time

container, unit, line = sys.argv[1:]
command = ['incus', 'exec', '--project', 'orbit-instances', container, '--', 'journalctl',
           '--follow', '--lines=100', '--no-pager', '--output=cat', '--unit', unit]
with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as journal:
    deadline = time.monotonic() + 20
    data = b''
    found = False
    try:
        while not found:
            ready, _, _ = select.select([journal.stdout], [], [], max(0, deadline - time.monotonic()))
            if not ready:
                break
            chunk = os.read(journal.stdout.fileno(), 4096)
            if not chunk:
                break
            lines = (data + chunk).split(b'\n')
            data = lines.pop()
            found = line.encode() in (message.strip() for message in lines)
    finally:
        journal.terminate()
sys.exit(0 if found else 1)
'''
    done = run.fleet.sh(args['on'], shlex.join(['python3', '-c', script, args['container'], args['unit'], args['line']]),
                        timeout=25, read=True)
    if done.returncode:
        return ['the Schedule did not produce its expected journal output']
    return []


# Moves a deferred busy-swap retry's `next_retry_at` to now, so the restarted Gateway resumes it at
# once instead of after the 30, 60 or 120 s wait. Only the wait changes: the stored attempt, its
# retries and its history stay, and the Gateway's own restart path admits the retry.
RETRY_DUE = r'''
import sqlite3, sys
with sqlite3.connect(sys.argv[1], timeout=10) as connection:
    changed = connection.execute(
        "UPDATE hub_fleet_rollout SET latest = json_set(latest, '$.next_retry_at', "
        "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) "
        "WHERE id = 1 AND json_extract(latest, '$.status') = 'deferred' "
        "AND json_extract(latest, '$.next_retry_at') IS NOT NULL"
    )
    assert changed.rowcount == 1, 'no deferred busy-swap retry is stored'
'''


@registry.step('gateway_restart', ('act',), set(), {'retry_due'}, lock='global')
def gateway_restart(run, args):
    """Restart the clone Gateway; with `retry_due`, make the stored deferred retry due first."""
    if not getattr(run.fleet, 'slice5_clone', False):
        raise steps.Infra('gateway_restart requires the disposable slice5 runner')
    command = 'systemctl stop orbit-hub.service'
    if args.get('retry_due'):
        command += ' && ' + shlex.join(['python3', '-c', RETRY_DUE, '/var/lib/orbit/hub.db'])
    command += ' && systemctl start orbit-hub.service'
    done = run.fleet.sh('gateway', command, timeout=60)
    if done.returncode:
        run.fleet.sh('gateway', 'systemctl start orbit-hub.service', timeout=60)
        return [f'gateway: restart failed: {done.stderr.strip()[-240:]}']
    run.fleet.wait_gateway_ready()
    return []


# Fixtures the 3-guest fan-out clone cannot provide yet. Each is declared so its cases validate,
# and `validate` refuses any case that uses one unless the case is `pending` and names it.
registry.register(
    # Opens a development replica transfer from `on` to the second development node `destination`
    # and keeps its relay streaming, so the agent refuses a swap with busy_reason replica_transfer.
    # Binds `${as}.operation`. Needs a second same-Cluster app-dev node with a direct LAN path.
    'replica_relay_hold', None, ('setup', 'act'), {'on', 'destination', 'as'}, lock='global',
    names_node=True, binds=lambda args: (f"{args['as']}.operation",))
registry.register(
    # Lets the held transfer finish and checks that its replica Operation succeeded and that the
    # destination copy matches the source snapshot byte for byte.
    'replica_relay_finish', None, ('act', 'expect'), {'relay'}, lock='global')
registry.register(
    # Serves a synthetic GitHub API on the clone (ORBIT_GITHUB_API_URL with a synthetic App) that
    # publishes a builds-main Gateway and Linux agent pair with passing checks for the running
    # Gateway commit and a new agent commit built from the same source. `agent: bad` publishes a
    # binary that fails its health check. Binds `${as}.gateway_sha` and `${as}.agent_sha`.
    'release_source_fixture', None, ('setup',), {'as'}, {'agent'}, lock='global',
    binds=lambda args: (f"{args['as']}.gateway_sha", f"{args['as']}.agent_sha"))
registry.register(
    # Publishes a newer descendant agent commit on the same synthetic source and wakes automation.
    # Binds `${as}.agent_sha`.
    'release_source_publish', None, ('act',), {'source', 'as'}, lock='global',
    binds=lambda args: (f"{args['as']}.agent_sha",))
registry.register(
    # Serves a healthy candidate agent build (the clone runtime's source with another commit stamp) on the
    # clone and plants it as the desired pin of the app-dev and app-prod agent Tools, as bad_agent_pins does.
    'agent_candidate_pins', None, ('setup',), set(), lock='global')
registry.register(
    # Makes the next role converge of `on` fail with a role error that is not a busy swap, and
    # undoes it when the case ends.
    'converge_fault', None, ('setup', 'act'), {'on'}, lock='global', names_node=True)
