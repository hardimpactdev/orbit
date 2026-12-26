"""Steps of the Conn Server -> Orbit Agent -> Hub event path proof (`swamp/proof/conn/event-path.cases.yaml`).

- `event_path_guard` (setup) refuses the proof unless the runner works inside a disposable fan-out clone whose inner
  fleet uses the clone's own isolated NATS, and unless the Orbit Agent on the proof node is the agent the inner Hub
  distributes (one build). It sends nothing to the fleet before those checks pass.
- `conn_server` calls the task copy's Conn Server from inside the copy, with a short-lived session it issues and revokes
  itself: an MCP tool call, or a read of one thread (its title, Orbit Project and runtime requests). The session token
  never leaves the copy's process and is never printed.
- `relay_cut` cuts the Orbit Agent's connection to the copy's Conn Server on the proof node, and blocks it from connecting
  again, until it is restored. Cleanup always restores it. It changes only the clone's proof node, never production code.
- `conn_events` (expect) reads the observations Hub received for one Instance from the clone's JetStream stream
  (`step_ops/nats_observations.py`) and checks them against the exact expected event list with `check_events`.

`check_events` is the offline checker: given the recorded event list and the expected one, it names each dropped,
duplicated, unexpected, mistyped or reordered event. The unit tests in `tests/test_conn_event_path.py` mutate only its
recorded input to prove a dropped and a duplicated event each fail on their own.
"""
from pathlib import Path
import json
import os
import re
import shlex
import socket
import time

import fleet as fleet_module
import registry
import steps

READER = Path(__file__).resolve().with_name('nats_observations.py')
MARKER = Path('/etc/orbit/orbit-fanout')
CLONE_ADDRESSES = {'gateway': '10.232.2.11', 'app-dev': '10.232.2.12', 'app-prod': '10.232.2.13'}
HUB_URL = 'http://10.232.2.11:8080'
INCUS_PROJECT = 'orbit-instances'
AGENT_UID = 2750
STATE_PARENT = '/home/agent/.conn'
CONN_SERVER_BINARY = '/opt/conn-server/current/conn-server'
CUT_TABLE = 'orbit_proof_relay_cut'
EVENT_TYPES = {
    'waiting_for_input': ('input', 'approval'),
    'input_resolved': ('cleared',),
    'turn_finished': ('turn_finished',),
    'turn_failed': ('turn_failed',),
    'work_settled': ('work_settled',),
    'wait_refused': ('wait_refused',),
}
SECRET_KEYS = re.compile(r'token|secret|password|authorization|seed', re.I)


# The offline checker.

def check_events(recorded, expected):
    """Every way the recorded observations differ from the expected list, in order; empty when they match exactly.

    `recorded` is what Hub received, oldest first: dicts with at least `event_id` and `type`. `expected` lists each
    event once, in the order Hub must receive it: dicts with `id` and `type`. Each expected event must arrive exactly
    once (a missing one is dropped, a repeated one duplicated), nothing else may arrive, each must have its type and
    the event ID's own kind, and they must arrive in order.
    """
    problems = []
    wanted = [str(item['id']) for item in expected]
    types = {str(item['id']): item['type'] for item in expected}
    if len(set(wanted)) != len(wanted):
        return ['the expected list names an event twice']
    seen = [str(event.get('event_id')) for event in recorded]
    for event_id in wanted:
        count = seen.count(event_id)
        if count == 0:
            problems.append(f'dropped event {event_id}')
        elif count > 1:
            problems.append(f'duplicated event {event_id}: received {count} times')
    for event_id in dict.fromkeys(seen):
        if event_id not in types:
            problems.append(f'unexpected event {event_id}')
    for event in recorded:
        event_id = str(event.get('event_id'))
        if event_id not in types:
            continue
        if event.get('type') != types[event_id]:
            problems.append(f"event {event_id}: type {event.get('type')}, expected {types[event_id]}")
        kind = id_kind(event_id, event.get('thread_id'))
        if event.get('type') not in EVENT_TYPES.get(kind, ()):
            problems.append(f"event {event_id}: its ID names {kind}, not a {event.get('type')} event")
    first = [event_id for event_id in dict.fromkeys(seen) if event_id in types]
    if first != [event_id for event_id in wanted if event_id in first]:
        problems.append(f'events out of order: received {first}, expected {wanted}')
    return problems


def id_kind(event_id, thread_id=None):
    """The kind an event ID names (`<thread>:<kind>:<run or request>`); thread and request IDs may hold colons."""
    if thread_id and event_id.startswith(f'{thread_id}:'):
        return event_id[len(thread_id) + 1:].split(':', 1)[0]
    return next((part for part in event_id.split(':') if part in EVENT_TYPES), None)


# The clone guard.

def marker_problems(text, hostname):
    """What the fan-out fence marker says against this being a disposable clone named `hostname`."""
    settings = dict(line.split('=', 1) for line in text.splitlines() if '=' in line and not line.startswith('#'))
    problems = []
    if settings.get('FANOUT_CONTAINER') != hostname:
        problems.append('the fan-out marker does not name this clone')
    base = settings.get('FANOUT_BASE', '')
    if not base or not settings.get('FANOUT_FROM', '').startswith(f'{base}/'):
        problems.append('the fan-out marker names no base snapshot')
    if settings.get('FANOUT_HOST') not in ('beast', 'shark', 'sabre'):
        problems.append('the fan-out marker names no fan-out host')
    return problems


def env_value(text, key):
    found = None
    for line in text.splitlines():
        if line.startswith(key + '='):
            found = line[len(key) + 1:].strip()
    return found


@registry.step('event_path_guard', ('setup',), set(), {'node'}, lock='global')
def event_path_guard(run, args):
    """Refuse unless this is a disposable fan-out clone with its own isolated NATS and one Hub and agent build."""
    node = args.get('node', 'app-dev')
    if not MARKER.is_file():
        raise steps.Infra('event_path_guard: no fan-out marker /etc/orbit/orbit-fanout: run inside a disposable clone')
    problems = marker_problems(MARKER.read_text(), socket.gethostname())
    if any(key.startswith(('ORBIT_PROOF_HUB_URL', 'ORBIT_PROOF_CLONE', 'INCUS_REMOTE')) for key in os.environ):
        problems.append('the proof uses the clone-local Incus and Hub, not an override')
    if run.fleet.hub_url.rstrip('/') != HUB_URL:
        problems.append(f'the Hub URL is not the clone gateway {HUB_URL}')
    for role, address in CLONE_ADDRESSES.items():
        if run.fleet.nodes.get(role, {}).get('ip') != address:
            problems.append(f'{role} is not the clone guest at {address}')
    if problems:
        raise steps.Infra('event_path_guard: ' + '; '.join(problems))
    # Read only from here: the guests' own NATS configuration and the Orbit Agent's binary.
    hub_env = run.fleet.sh('gateway', 'cat /etc/orbit/hub.env', timeout=10, read=True)
    agent_env = run.fleet.sh(node, "sed -n 's/^ORBIT_NATS_URL=//p' /etc/orbit/agent.env", timeout=10, read=True)
    if hub_env.returncode or agent_env.returncode:
        raise steps.Infra('event_path_guard: cannot read the guests\' NATS configuration')
    if env_value(hub_env.stdout, 'ORBIT_NATS_URL') != 'nats://127.0.0.1:4222':
        problems.append('the inner Hub does not use its own NATS server')
    if env_value(hub_env.stdout, 'ORBIT_AGENT_NATS_URL') != f"nats://{CLONE_ADDRESSES['gateway']}:4222":
        problems.append('the inner Hub does not send its agents to the clone NATS')
    if agent_env.stdout.strip().splitlines()[-1:] != [f"nats://{CLONE_ADDRESSES['gateway']}:4222"]:
        problems.append(f'the Orbit Agent on {node} does not use the clone NATS')
    built = run.fleet.sh('gateway', 'sha256sum /opt/orbit-agent/current/bin/orbit-agent', timeout=30, read=True)
    running = run.fleet.sh(node, 'sha256sum "/proc/$(systemctl show -p MainPID --value orbit-agent.service)/exe"',
                           timeout=30, read=True)
    built_sha = built.stdout.split()[:1]
    if built.returncode or running.returncode or not built_sha or running.stdout.split()[:1] != built_sha:
        problems.append(f'the Orbit Agent on {node} is not the agent build the inner Hub distributes')
    if problems:
        raise steps.Infra('event_path_guard: ' + '; '.join(problems))
    run.evidence_text('event-path-guard.json', json.dumps({
        'clone': socket.gethostname(), 'hub_url': run.fleet.hub_url, 'nats': 'nats://127.0.0.1:4222',
        'agent_sha256': built_sha[0], 'node': node,
    }, indent=2, sort_keys=True))
    return []


# Calls to the task copy's Conn Server, from inside the copy.

# Runs as `agent` inside the copy: issues a session, makes one call, revokes the session. Prints JSON without the token.
CONN_SERVER_CALL = r'''
import json, subprocess, sys, time, urllib.request
req = json.load(sys.stdin)
binary, base = req['binary'], req['base_dir']
def cli(*args):
    done = subprocess.run([binary, *args, '--base-dir', base], capture_output=True, text=True, timeout=60)
    if done.returncode:
        raise SystemExit('the Conn Server CLI refused ' + ' '.join(args[:3]))
    return done.stdout
issued = json.loads(cli('auth', 'session', 'issue', '--subject', 'orbit-proof-event-path', '--label', 'Orbit proof',
                        '--ttl', '10m', '--scope', 'orchestration:read', '--scope', 'orchestration:operate', '--json'))
token, sid = issued['token'], issued['sessionId']
origin = 'http://127.0.0.1:3773'
def http(method, path, body=None, headers=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(origin + path, data=data, method=method)
    request.add_header('Authorization', 'Bearer ' + token)
    for key, value in (headers or {}).items():
        request.add_header(key, value)
    if data is not None:
        request.add_header('Content-Type', 'application/json')
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request, timeout=60) as reply:
        return dict(reply.headers), reply.read().decode()
def rpc(text):
    for line in text.splitlines():
        if line.startswith('data:'):
            found = json.loads(line[5:])
            if 'result' in found or 'error' in found:
                return found
    return json.loads(text)
try:
    if req.get('tool'):
        mcp = {'Accept': 'application/json, text/event-stream', 'MCP-Protocol-Version': '2025-06-18'}
        headers, _ = http('POST', '/mcp', {'jsonrpc': '2.0', 'id': 0, 'method': 'initialize', 'params': {
            'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'orbit-proof', 'version': '1'}}}, mcp)
        session = {key.lower(): value for key, value in headers.items()}['mcp-session-id']
        mcp['Mcp-Session-Id'] = session
        http('POST', '/mcp', {'jsonrpc': '2.0', 'method': 'notifications/initialized'}, mcp)
        _, text = http('POST', '/mcp', {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                                         'params': {'name': req['tool'], 'arguments': req.get('arguments') or {}}}, mcp)
        found = rpc(text).get('result') or {}
        print(json.dumps({'is_error': bool(found.get('isError')), 'result': found.get('structuredContent')}))
    else:
        _, text = http('GET', '/api/orchestration/threads/' + req['thread'], headers={'X-Conn-Orchestration-Protocol': '2'})
        projection = json.loads(text).get('projection') or {}
        thread = projection.get('thread') or {}
        requests = [{'id': r.get('id'), 'kind': r.get('kind'), 'status': r.get('status')}
                    for r in projection.get('runtimeRequests') or []]
        def only(found):
            return found[0] if len(found) == 1 else None
        pending = [r for r in requests if r['status'] == 'pending']
        print(json.dumps({'thread_id': req['thread'], 'title': thread.get('title'),
                          'orbit_project': thread.get('orbitProject'), 'status': thread.get('status'),
                          'requests': requests,
                          'pending_question': only([r['id'] for r in pending if r['kind'] == 'user_input']),
                          'pending_approval': only([r['id'] for r in pending
                                                    if r['kind'] not in ('user_input', 'auth_refresh')])}))
finally:
    cli('auth', 'session', 'revoke', sid)
'''.strip()


def redacted(value):
    """A copy of a Conn Server reply without any value whose key names a secret."""
    if isinstance(value, dict):
        return {key: '[redacted]' if SECRET_KEYS.search(str(key)) else redacted(item) for key, item in value.items()}
    if isinstance(value, list):
        return [redacted(item) for item in value]
    return value


def conn_server_command(instance, request):
    """The guest command that runs `CONN_SERVER_CALL` as `agent` inside the copy `instance-<id>`."""
    container = f'instance-{int(instance)}'
    return shlex.join(['incus', 'exec', '--project', INCUS_PROJECT, '--user', str(AGENT_UID),
                       '--group', str(AGENT_UID), '--cwd', '/home/agent', '--env', 'HOME=/home/agent',
                       container, '--', 'python3', '-I', '-c', CONN_SERVER_CALL]), json.dumps(request)


@registry.step(
    'conn_server',
    ('act', 'expect'),
    {'instance'},
    {'on', 'tool', 'arguments', 'thread', 'expect', 'save', 'until_seconds'},
    lock='global',
    names_node=True,
)
def conn_server(run, args):
    """Call the copy's Conn Server (`tool` and `arguments`), or read one `thread`, and check the reply.

    `expect` checks the reply (`is_error` and `result` for a call; `title`, `orbit_project`, `status`, `requests` and
    the IDs `pending_question` and `pending_approval`, each null unless exactly one is pending, for a thread). `until_seconds` reads again until the checks pass. `save` binds reply paths to names.
    """
    if bool(args.get('tool')) == bool(args.get('thread')):
        raise steps.Infra('conn_server: name a tool or a thread')
    node = args.get('on', 'app-dev')
    request = {'binary': CONN_SERVER_BINARY, 'base_dir': f"{STATE_PARENT}/instance-{int(args['instance'])}"}
    if args.get('tool'):
        request.update(tool=str(args['tool']), arguments=args.get('arguments') or {})
    else:
        request['thread'] = str(args['thread'])
    command, stdin = conn_server_command(args['instance'], request)
    deadline = time.monotonic() + float(args.get('until_seconds') or 0)
    while True:
        done = run.fleet.sh(node, command, timeout=120, stdin_text=stdin)
        if done.returncode:
            raise steps.Infra(f'conn_server {node}: {(done.stderr.strip().splitlines() or ["the call failed"])[-1][-240:]}')
        reply = redacted(json.loads(done.stdout))
        failures = steps.check_json(reply, args.get('expect') or [])
        if not failures or time.monotonic() >= deadline:
            break
        time.sleep(3)
    run.calls += 1
    run.evidence_text(f'conn-server-{run.calls}.json', json.dumps({
        'tool': args.get('tool'), 'thread': args.get('thread'), 'reply': reply}, indent=2, sort_keys=True))
    if not failures:
        for path, name in (args.get('save') or {}).items():
            run.names[name] = steps.json_value(reply, path)
    return [f'conn_server: {failure}' for failure in failures]


# The relay disconnect.

# $1 Incus project, $2 container: the address the copy's Conn Server is published on for the Orbit Agent (`tcp:IP:PORT`).
CUT = r'''
set -eu
listen=$(incus --project "$1" config device get "$2" conn listen)
address=${listen#tcp:}
ip=${address%:*}
port=${address##*:}
nft add table inet orbit_proof_relay_cut
nft add chain inet orbit_proof_relay_cut out '{ type filter hook output priority -10; }'
nft add rule inet orbit_proof_relay_cut out ip daddr "$ip" tcp dport "$port" reject with tcp reset
ss -K dst "$ip" dport = "$port" >/dev/null
test "$(ss -Htn state established dst "$ip" dport = "$port" | wc -l)" = 0
'''.strip()
RESTORE = 'nft delete table inet orbit_proof_relay_cut 2>/dev/null || true'


@registry.step('relay_cut', ('act',), {'instance', 'cut'}, {'on'}, lock='global', names_node=True)
def relay_cut(run, args):
    """Cut (`cut: true`) or restore (`cut: false`) the Orbit Agent's connection to the copy's Conn Server on the node."""
    node = args.get('on', 'app-dev')
    held = getattr(run, 'relay_cuts', None)
    if held is None:
        held = run.relay_cuts = {}
    if args['cut']:
        if node in held and not held[node].stopped:
            return [f'relay_cut {node}: the relay is already cut']
        # Registered first: a cut that fails half way is still restored.
        held[node] = fleet_module.Background(run.fleet, node, RESTORE)
        run.background.append(held[node])
        done = run.fleet.sh(node, shlex.join(['bash', '-c', CUT, 'cut', INCUS_PROJECT, f"instance-{int(args['instance'])}"]),
                            timeout=60)
        return [f'relay_cut {node}: cut exited {done.returncode}: {done.stderr.strip()[-200:]}'] if done.returncode else []
    release = held.get(node)
    if release is None or release.stopped:
        return [f'relay_cut {node}: the relay is not cut']
    done = run.fleet.sh(node, release.stop_cmd, timeout=60)
    if done.returncode:
        return [f'relay_cut {node}: restore exited {done.returncode}']
    release.stopped = True
    return []


# What Hub received.

def recorded_events(run, instance):
    done = run.fleet.sh('gateway', shlex.join(['python3', '-I', '-c', READER.read_text(), str(int(instance))]),
                        timeout=120, read=True)
    if done.returncode:
        raise steps.Infra(f'conn_events: {(done.stderr.strip().splitlines() or ["the stream read failed"])[-1][-240:]}')
    return json.loads(done.stdout)


@registry.step('conn_events', ('expect',), {'instance', 'expect'}, {'until_seconds', 'settle_seconds'}, lock='read')
def conn_events(run, args):
    """The Instance's observations in the clone's stream are exactly `expect` (a list of `{id, type}`), in order.

    It reads until they match or `until_seconds` (default 180) pass, then reads once more after `settle_seconds`
    (default 10), so an event that arrives late, twice or out of turn still fails.
    """
    expected = args['expect']
    if not isinstance(expected, list) or not all(isinstance(item, dict) and set(item) == {'id', 'type'}
                                                 for item in expected):
        raise steps.Infra('conn_events: expect lists {id, type} mappings')
    deadline = time.monotonic() + float(args.get('until_seconds', 180))
    while True:
        document = recorded_events(run, args['instance'])
        problems = check_events(document['events'], expected)
        if not problems or time.monotonic() >= deadline:
            break
        time.sleep(2)
    if not problems:
        time.sleep(float(args.get('settle_seconds', 10)))
        document = recorded_events(run, args['instance'])
        problems = check_events(document['events'], expected)
    run.calls += 1
    run.evidence_text(f'conn-events-{run.calls}.json', json.dumps({
        'instance': args['instance'], 'expected': expected, 'recorded': document, 'problems': problems,
    }, indent=2, sort_keys=True))
    return [f'conn_events: {problem}' for problem in problems]
