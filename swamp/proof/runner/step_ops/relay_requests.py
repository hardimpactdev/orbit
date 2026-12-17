"""Relay proof steps: real Station events through the Technician and the clone's own NATS into the Hub.

A task copy's Conn Station opens a question and an approval at once. These steps read what the Technician
(`orbit-agent` on `app-dev`) stored in the clone's Conn observations stream after every transition, check the exact
event identities with `relay_events.Ledger`, read the Hub's open requests from its task workflow, cut and restore the
Technician's link to the Station, answer the hidden question at the Station while the relay is cut, and restart the
Technician to replay its stream.

Two scripts run on the guests: `swamp/proof/task/relay_stream.py` on `gateway` (reads the stream as the Gateway's NATS
user; its secret never leaves the guest) and `swamp/proof/task/station_requests.py` on `app-dev` (a short-lived Station
session under the proof's own subject, revoked before it exits). `relay_guard` refuses the run unless the runner is
inside a fan-out clone and both the Gateway and the Technician use the clone's own NATS server.
"""
import ipaddress
import json
import re
import shlex
import socket
import time
from pathlib import Path
from urllib.parse import urlsplit

import fleet as fleet_module
import registry
import relay_events
import steps

TASK = Path(__file__).resolve().parents[2] / 'task'
STREAM_SCRIPT = TASK / 'relay_stream.py'
STATION_SCRIPT = TASK / 'station_requests.py'
FOLDER = '/run/orbit-proof-relay'
GATEWAY_ENV = '/etc/orbit/gateway.env'
AGENT_ENV = '/etc/orbit/agent.env'
MARKER = Path('/etc/orbit/orbit-fanout')
NODE = 'app-dev'
AGENT = 'orbit-agent'
AGENT_SIGNAL = 'systemctl kill --kill-whom=main --signal={} orbit-agent.service'
REASONS = {'agent_question': 'input', 'approval': 'approval'}
KINDS = ('input', 'approval')


# ---- pure checks (unit tested) ---------------------------------------------------------------------------------

def nats_host(url):
    """The host of a `nats://host:port` URL, or None for any other shape."""
    if not url:
        return None
    try:
        parts = urlsplit(url.strip().strip('"\''))
        if (parts.scheme != 'nats' or not parts.hostname or parts.port not in (None, 4222)
                or parts.username is not None or parts.password is not None or parts.path or parts.query
                or parts.fragment or len(url.splitlines()) != 1):
            return None
        return parts.hostname
    except ValueError:
        return None


def target_problems(marker_text, hostname, gateway_url, gateway_ip):
    problems = []
    if marker_text is None:
        problems.append(f'the runner is not inside a fan-out clone ({MARKER} is missing)')
    else:
        settings = dict(line.split('=', 1) for line in marker_text.splitlines() if '=' in line)
        base = settings.get('FANOUT_BASE')
        if (settings.get('FANOUT_CONTAINER') != hostname or not base or base == hostname
                or not re.fullmatch(r'orbit-2d6-proof-[a-z0-9][a-z0-9-]*', hostname)
                or settings.get('FANOUT_HOST') not in ('beast', 'shark')
                or not re.fullmatch(re.escape(base) + r'/[^/\s]+', settings.get('FANOUT_FROM', ''))):
            problems.append('the fan-out marker does not name this clone and its source snapshot on a proof host')
    try:
        private = ipaddress.ip_address(gateway_ip).is_private
    except ValueError:
        private = False
    if not private:
        problems.append('the inner gateway does not have a private address')
    if gateway_url != f'http://{gateway_ip}:8080':
        problems.append('the runner does not talk to the inner gateway guest')
    return problems


def isolation_problems(marker_text, hostname, gateway_url, gateway_nats, agent_nats, gateway_ip):
    """Only the disposable clone's inner server on the standard NATS port is admissible."""
    problems = target_problems(marker_text, hostname, gateway_url, gateway_ip)
    if nats_host(gateway_nats or 'nats://127.0.0.1:4222') not in ('127.0.0.1', gateway_ip):
        problems.append('the Gateway NATS URL is not the inner gateway guest')
    if nats_host(agent_nats) != gateway_ip:
        problems.append('the Technician NATS URL is not the inner gateway guest')
    return problems


# Read the public INFO greeting without authenticating. Nothing but the server ID leaves the guest.
SERVER_ID = """
import json, socket, sys
with socket.create_connection((sys.argv[1], 4222), timeout=4) as sock:
    line = sock.makefile('rb').readline(32768)
    if not line.startswith(b'INFO '):
        sys.exit(1)
    info = json.loads(line[5:])
    if info.get('cluster') or info.get('connect_urls') or info.get('leafnode_urls'):
        sys.exit(1)
    print(info.get('server_id') or '')
"""


def preflight(fleet):
    """Refuse the wrong target before guest writes, node setup or any Gateway API call."""
    if fleet.outer_clone or fleet.incus_project not in (None, 'default'):
        raise steps.Infra('relay_guard: run inside the disposable clone without Incus overrides')
    ip = fleet.nodes['gateway']['ip']
    marker = MARKER.read_text() if MARKER.is_file() else None
    target = marker, socket.gethostname(), fleet.gateway_url
    problems = target_problems(*target, ip)
    if problems:
        raise steps.Infra('relay_guard: ' + '; '.join(problems))
    endpoints = []
    for node, env in (('gateway', GATEWAY_ENV), (NODE, AGENT_ENV)):
        result = fleet.sh(node, f"sed -n 's/^ORBIT_NATS_URL=//p' {env}", timeout=10, read=True)
        if result.returncode:
            raise steps.Infra('relay_guard: the NATS URLs could not be read')
        endpoints.append(result.stdout.strip())
    problems = isolation_problems(*target, *endpoints, ip)
    if problems:
        raise steps.Infra('relay_guard: ' + '; '.join(problems))
    servers = set()
    for node, host in (('gateway', '127.0.0.1'), (NODE, ip)):
        result = fleet.sh(node, shlex.join(['python3', '-I', '-c', SERVER_ID, host]), timeout=10, read=True)
        if result.returncode or not re.fullmatch(r'N[A-Z2-7]{55}', result.stdout.strip()):
            raise steps.Infra(f'relay_guard: no isolated NATS server ID on {node}')
        servers.add(result.stdout.strip())
    if len(servers) != 1:
        raise steps.Infra('relay_guard: the Gateway and Technician see different NATS servers')
    return servers.pop()


def hub_open_requests(state_text, expected_run=None):
    """The open requests the Hub holds for a task's accepted turn, as {request_id: kind}, from `task_workflows.state`.

    Raises ValueError unless the state holds exactly one accepted turn (an object with `run_id` and `requests`), or
    when a request is unreadable or held twice.
    """
    state = json.loads(state_text)
    found = []

    def walk(value):
        if isinstance(value, dict):
            if isinstance(value.get('requests'), list) and 'run_id' in value:
                found.append(value)
            for item in value.values():
                walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)
    walk(state)
    if len(found) != 1:
        raise ValueError(f'the workflow holds {len(found)} accepted turns')
    if expected_run is not None and found[0]['run_id'] != expected_run:
        raise ValueError(f"the Hub accepted run {found[0]['run_id']}, expected {expected_run}")
    open_now = {}
    for request in found[0]['requests']:
        if not isinstance(request, dict) or request.get('reason') not in REASONS or not isinstance(request.get('id'), str):
            raise ValueError(f'unreadable Hub request {request!r}')
        if request['id'] in open_now:
            raise ValueError(f"the Hub holds request {request['id']} twice")
        open_now[request['id']] = REASONS[request['reason']]
    return open_now


def open_map(value):
    """`expect_open` as {request_id: kind}: a list of `[request_id, kind]` pairs (placeholders resolve in values, not
    in mapping keys), or a mapping. Raises ValueError on any other shape, an unknown kind or a repeated ID."""
    pairs = list(value.items()) if isinstance(value, dict) else value
    if pairs is None:
        return {}
    if not isinstance(pairs, list):
        raise ValueError('expect_open must be a list of [request_id, kind] pairs')
    wanted = {}
    for pair in pairs:
        if not isinstance(pair, (list, tuple)) or len(pair) != 2 or str(pair[1]) not in KINDS or not str(pair[0]):
            raise ValueError(f'expect_open entry {pair!r} is not [request_id, input|approval]')
        if str(pair[0]) in wanted:
            raise ValueError(f'expect_open names {pair[0]} twice')
        wanted[str(pair[0])] = str(pair[1])
    return wanted


def _open_arg(args):
    try:
        return open_map(args.get('expect_open'))
    except ValueError as error:
        raise steps.Infra(str(error)) from error


def open_problems(where, got, want):
    """Exact comparison of two {request_id: kind} maps."""
    problems = []
    for request in sorted(set(want) - set(got)):
        problems.append(f'{where}: request {request} ({want[request]}) is not open')
    for request in sorted(set(got) - set(want)):
        problems.append(f'{where}: request {request} ({got[request]}) is open but not expected')
    for request in sorted(set(got) & set(want)):
        if got[request] != want[request]:
            problems.append(f'{where}: request {request} is {got[request]}, expected {want[request]}')
    return problems


def station_pair(open_rows):
    """The one question and one approval the Station holds open together, on one thread and run.

    Returns ({'thread', 'run', 'input', 'approval', 'first', 'second'}, problems); `first` and `second` are the wait
    event IDs in the required delivery order, question before approval.
    """
    kinds = sorted(str(row.get('kind')) for row in open_rows)
    if kinds != sorted(KINDS):
        return None, [f'the Station holds {kinds}, not one question and one approval']
    threads = {row.get('thread_id') for row in open_rows}
    runs = {row.get('run_id') for row in open_rows}
    if len(threads) != 1 or len(runs) != 1 or None in threads or None in runs:
        return None, ['the question and the approval are not on one thread and run']
    pair = {'thread': threads.pop(), 'run': runs.pop()}
    for row in open_rows:
        if not row.get('request_id') or row.get('event_id') != f"{pair['thread']}:waiting_for_input:{row['request_id']}":
            return None, ['the Station wait has no matching event identity']
        pair[row['kind']] = row['request_id']
        pair['first' if row['kind'] == 'input' else 'second'] = row['event_id']
    if pair['input'] == pair['approval']:
        return None, ['the Station used the same ID for both requests']
    return pair, []


def socket_lines(ss_output, process=AGENT):
    """The `ss -p` lines of `process`'s sockets."""
    return [line for line in ss_output.splitlines() if f'(("{process}"' in line]


def parse_listen(text):
    """(host, port) of a proxy device's `tcp:A.B.C.D:P` listen value; None otherwise."""
    found = re.fullmatch(r'tcp:(\d{1,3}(?:\.\d{1,3}){3}):(\d{1,5})', text.strip())
    if not found or not 0 < int(found[2]) < 65536:
        return None
    return found[1], int(found[2])


def tap_ids(text):
    """The event IDs of a tap file's lines, and how many lines it could not read."""
    ids, bad = [], 0
    for line in text.splitlines():
        try:
            ids.append(json.loads(line)['observation']['event_id'])
        except (ValueError, KeyError, TypeError):
            bad += 1
    return ids, bad


# ---- guest plumbing ----------------------------------------------------------------------------------------------

def _state(run, name):
    relays = getattr(run, 'relays', None)
    if relays is None or name not in relays:
        raise steps.Infra(f'relay {name!r} has no relay_guard in this case')
    return relays[name]


def _evidence(run, kind, document):
    run.calls += 1
    run.evidence_text(f'{kind}-{run.calls}.json', json.dumps(steps.redacted(document), indent=2, sort_keys=True))


def _install(run, node, path):
    done = run.fleet.sh(node, f'mkdir -p -m 700 {FOLDER} && cat > {FOLDER}/{path.name}', stdin_text=path.read_text())
    if done.returncode:
        raise steps.Infra(f'relay: install {path.name} on {node}: {done.stderr.strip()[-200:]}')


def _guest_json(run, node, argv, what, timeout=60, read=True):
    done = run.fleet.sh(node, shlex.join(argv), timeout=timeout, read=read)
    if done.returncode:
        raise steps.Infra(f'relay: {what} on {node}: {done.stderr.strip()[-240:]}')
    try:
        return json.loads(done.stdout)
    except ValueError as error:
        raise steps.Infra(f'relay: {what} on {node} printed no JSON') from error


def _allow(state):
    return [item for host in state['allow'] for item in ('--allow-host', host)]


def _read(run, state, instance=None):
    """The records on app-dev's subject after the relay's cursor (for one Instance when `instance` is set)."""
    argv = ['python3', '-I', f'{FOLDER}/{STREAM_SCRIPT.name}', 'read', '--env', GATEWAY_ENV, *_allow(state),
            '--node', NODE, '--after-seq', str(state['after'])]
    if instance is not None:
        argv += ['--instance', str(instance)]
    document = _guest_json(run, 'gateway', argv, 'stream read', timeout=120)
    records = document.get('records')
    if not isinstance(records, list) or not isinstance(document.get('last_seq'), int):
        raise steps.Infra('relay: the stream read has no records or last_seq')
    return records, document['last_seq']


def _container(run, state, instance):
    containers = state.setdefault('containers', {})
    if instance not in containers:
        reply = run.fleet.api({'path': f'/api/v1/instances/{instance}'}, timeout=30)
        container = fleet_module.dot_at(reply.get('body'), 'data.container')
        if reply['status'] != 200 or not isinstance(container, str) or not re.fullmatch(r'[A-Za-z0-9-]{1,63}', container):
            raise steps.Infra(f'relay: Instance {instance} has no container (HTTP {reply["status"]})')
        containers[instance] = container
    return containers[instance]


def _station(run, state, instance, command, *extra, timeout=90):
    argv = ['python3', '-I', f'{FOLDER}/{STATION_SCRIPT.name}', command, '--instance', str(instance),
            '--container', _container(run, state, instance), *extra]
    return _guest_json(run, NODE, argv, f'station {command}', timeout=timeout, read=False)


FIND_LISTEN = (
    'set -eu; c=$1; '
    'p=$(incus list --all-projects --format json | python3 -I -c '
    '\'import json,sys; r=[i["project"] for i in json.load(sys.stdin) if i["name"]==sys.argv[1]]; '
    'print(r[0] if len(r)==1 else "")\' "$c"); '
    'test -n "$p"; incus config device get --project "$p" "$c" conn listen'
)


def _published(run, state, instance):
    """The node address the Instance's `conn` proxy device publishes the Station on: the Technician's peer."""
    addresses = state.setdefault('published', {})
    if instance not in addresses:
        container = _container(run, state, instance)
        done = run.fleet.sh(NODE, shlex.join(['bash', '-c', FIND_LISTEN, '_', container]), timeout=30, read=True)
        found = parse_listen(done.stdout) if done.returncode == 0 else None
        if not found:
            raise steps.Infra(f'relay: Instance {instance} publishes no Conn Station ({done.stderr.strip()[-160:]})')
        addresses[instance] = found
    return addresses[instance]


def _agent_links(run, host, port):
    """The Technician's established TCP links to the Station's published address."""
    done = run.fleet.sh(NODE, f'ss -Htnp state established dst {host} dport = :{port}', timeout=15, read=True)
    if done.returncode:
        raise steps.Infra(f'relay: ss on {NODE}: {done.stderr.strip()[-160:]}')
    return socket_lines(done.stdout)


def _wait_links(run, host, port, want, seconds):
    deadline = time.monotonic() + seconds
    while True:
        if bool(_agent_links(run, host, port)) == want:
            return True
        if time.monotonic() > deadline:
            return False
        time.sleep(1)


# ---- steps -------------------------------------------------------------------------------------------------------

@registry.step('relay_guard', ('setup',), {'as'}, lock='global')
def relay_guard(run, args):
    """Fail closed unless NATS is the clone's own; install the guest scripts and set the stream cursor."""
    gateway_ip = run.fleet.nodes['gateway']['ip']
    server_id = preflight(run.fleet)
    run.background.append(fleet_module.Background(run.fleet, 'gateway', f'rm -rf {FOLDER}'))
    run.background.append(fleet_module.Background(run.fleet, NODE, f'rm -rf {FOLDER}'))
    _install(run, 'gateway', STREAM_SCRIPT)
    _install(run, NODE, STATION_SCRIPT)
    state = {'allow': ['127.0.0.1', gateway_ip], 'after': 0, 'ledger': None, 'instance': None,
             'transitions': [], 'cut': None}
    if not hasattr(run, 'relays'):
        run.relays = {}
    run.relays[args['as']] = state
    checked = _guest_json(run, 'gateway', ['python3', '-I', f'{FOLDER}/{STREAM_SCRIPT.name}', 'check', '--env',
                                           GATEWAY_ENV, *_allow(state)], 'stream check')
    if checked.get('server_id') != server_id:
        raise steps.Infra('relay_guard: the stream is on a different NATS server')
    _, state['after'] = _read(run, state)
    _evidence(run, 'relay-guard', {'stream': checked.get('stream'), 'messages': checked.get('messages'),
                                   'cursor': state['after'], 'allow': state['allow']})
    return []


@registry.step(
    'relay_transition', ('setup', 'act', 'expect'), {'relay', 'transition', 'expect_new', 'expect_open'},
    {'instance', 'thread', 'run', 'expect_wire', 'until_seconds', 'settle_seconds'}, lock='global')
def relay_transition(run, args):
    """Check the exact events one transition stored in the stream, and the open requests after it.

    Before the task has an Instance (no `instance`), the transition must store nothing on app-dev's subject. With
    `instance`, the relay's ledger takes that Instance's records since the last transition. The initial waits must arrive
    in the prescribed order, even when the Station lists its snapshot in a different order.
    """
    state = _state(run, args['relay'])
    name, expect_new = args['transition'], [str(item) for item in args['expect_new'] or []]
    expect_open = _open_arg(args)
    instance = args.get('instance')
    instance = int(instance) if instance not in (None, '') else None
    deadline = time.monotonic() + float(args.get('until_seconds', 120))
    while expect_new:
        records, _ = _read(run, state, instance)
        if len(records) >= len(expect_new) or time.monotonic() > deadline:
            break
        time.sleep(2)
    # Give an event that must not come the time to come, then read the transition whole.
    time.sleep(float(args.get('settle_seconds', 10)))
    records, last = _read(run, state, instance)
    if instance is None:
        problems = [] if not records and not expect_new else [
            f'{name}: expected no stored events before the task has an Instance, got '
            f'{[record.get("observation", {}).get("event_id") for record in records]}']
        if expect_open:
            problems.append(f'{name}: open requests need an Instance')
    else:
        if state['ledger'] is None:
            state['ledger'], state['instance'] = relay_events.Ledger(instance, args.get('thread')), instance
        elif state['instance'] != instance:
            raise steps.Infra(f'{name}: the relay ledger follows Instance {state["instance"]}, not {instance}')
        problems = state['ledger'].advance(name, records, expect_new, expect_open)
        if 'run' in args:
            for record in records:
                obs = record.get('observation', {})
                if obs.get('type') in KINDS and obs.get('run_id') != args['run']:
                    problems.append(f"{name}: {obs.get('event_id')} did not belong to run {args['run']}")
        state['transitions'].append({'name': name, 'records': records, 'expect_new': expect_new,
                                     'expect_open': expect_open, 'thread': args.get('thread')})
    if 'expect_wire' in args:
        problems += check_wire(run, state, name, args['expect_wire'], finish=name == 'replay')
    state['after'] = max(state['after'], last)
    _evidence(run, 'relay-transition', {
        'transition': name, 'instance': instance, 'cursor': state['after'], 'expect_new': expect_new,
        'got_new': [record.get('observation', {}).get('event_id') for record in records],
        'expect_open': expect_open, 'problems': problems})
    return problems


def replay_problems(transitions, instance, mutation=None):
    """Problems of the recorded transitions replayed through a fresh ledger; `mutation` is (how, event_id)."""
    ledger = relay_events.Ledger(instance, transitions[0]['thread'] if transitions else None)
    problems = []
    for item in transitions:
        records = item['records']
        if mutation and any(record.get('observation', {}).get('event_id') == mutation[1] for record in records):
            records = relay_events.mutate(records, mutation[0], mutation[1])
        problems += ledger.advance(item['name'], records, item['expect_new'], item['expect_open'])
    return problems


def selftest_problems(transitions, instance, drop, duplicate):
    """(failures, results): the unchanged replay must pass; one dropped and one duplicated event must each fail."""
    if not transitions:
        return ['relay_selftest: no transition with an Instance was recorded'], {}
    results = {'unchanged': replay_problems(transitions, instance)}
    failures = [f'relay_selftest: the unchanged records fail: {results["unchanged"]}'] if results['unchanged'] else []
    recorded = {record.get('observation', {}).get('event_id') for item in transitions for record in item['records']}
    for how, target in (('drop', str(drop)), ('duplicate', str(duplicate))):
        if target not in recorded:
            failures.append(f'relay_selftest: {target} is not among the recorded events')
            continue
        results[how] = replay_problems(transitions, instance, (how, target))
        if not results[how]:
            failures.append(f'relay_selftest: the checker passed with {target} {how}d')
    return failures, results


@registry.step('relay_selftest', ('expect',), {'relay', 'drop', 'duplicate'}, lock='read')
def relay_selftest(run, args):
    """Replay the case's real records through fresh ledgers: unchanged they pass; one dropped event fails, and so
    does one duplicated event, each on its own."""
    state = _state(run, args['relay'])
    failures, results = selftest_problems(state['transitions'], state['instance'], args['drop'], args['duplicate'])
    _evidence(run, 'relay-selftest', {'drop': args['drop'], 'duplicate': args['duplicate'], 'results': results})
    return failures


@registry.step('relay_cut', ('act',), {'relay', 'instance'}, lock='global')
def relay_cut(run, args):
    """Disconnect the Technician from the Station: pause it, then destroy its TCP links to the Station's address.

    The Technician keeps its memory, as after a dropped stream. Cleanup resumes it if the case stops first.
    """
    state = _state(run, args['relay'])
    if state['cut'] is not None:
        return ['relay_cut: the relay is already cut']
    instance = int(args['instance'])
    host, port = _published(run, state, instance)
    if not _agent_links(run, host, port):
        return [f'relay_cut: the Technician has no link to the Station at {host}:{port} before the cut']
    # Registered first: a pause whose reply is lost is still released.
    resume = fleet_module.Background(run.fleet, NODE, AGENT_SIGNAL.format('CONT'))
    run.background.append(resume)
    state['cut'] = {'resume': resume, 'host': host, 'port': port}
    done = run.fleet.sh(NODE, AGENT_SIGNAL.format('STOP'))
    if done.returncode:
        return [f'relay_cut: pause exited {done.returncode}']
    killed = run.fleet.sh(NODE, f'ss -Htn -K state established dst {host} dport = :{port}', timeout=15)
    if killed.returncode:
        return [f'relay_cut: ss -K exited {killed.returncode}: {killed.stderr.strip()[-160:]}']
    if not _wait_links(run, host, port, False, 10):
        return [f'relay_cut: the Technician still holds a link to {host}:{port}']
    _evidence(run, 'relay-cut', {'instance': instance, 'station': f'{host}:{port}', 'links_after': 0})
    return []


@registry.step('relay_restore', ('act',), {'relay'}, {'seconds'}, lock='global')
def relay_restore(run, args):
    """Resume the Technician and wait until it holds a link to the Station again."""
    state = _state(run, args['relay'])
    cut = state['cut']
    if cut is None:
        return ['relay_restore: the relay is not cut']
    start_tap(run, state)
    done = run.fleet.sh(NODE, cut['resume'].stop_cmd)
    if done.returncode:
        return [f'relay_restore: resume exited {done.returncode}']
    cut['resume'].stopped = True
    state['cut'] = None
    if not _wait_links(run, cut['host'], cut['port'], True, float(args.get('seconds', 90))):
        return [f"relay_restore: the Technician did not reconnect to {cut['host']}:{cut['port']}"]
    return []


def start_tap(run, state):
    """Subscribe before resuming the Technician. Keep one subscription through the cold replay."""
    instance = state['instance']
    unit = f'orbit-proof-relay-tap-{instance}-{time.time_ns()}'
    out = f'{FOLDER}/{unit}.jsonl'
    command = ['python3', '-I', f'{FOLDER}/{STREAM_SCRIPT.name}', 'tap', '--env', GATEWAY_ENV, *_allow(state),
               '--node', NODE, '--instance', str(instance), '--out', out, '--seconds', '900', '--controlled']
    # The success marker requires a clean exit, including a final PONG. A partial file is never sufficient.
    tap = ['systemd-run', '--quiet', f'--unit={unit}', 'sh', '-ec', shlex.join(command) + f' && touch {out}.done']
    run.background.append(fleet_module.Background(run.fleet, 'gateway', f'systemctl stop {unit} 2>/dev/null || true'))
    started = run.fleet.sh('gateway', shlex.join(tap), timeout=30)
    if started.returncode:
        raise steps.Infra('relay: cannot launch NATS tap')
    _wait_marker(run, out + '.ready', unit)
    state['tap'] = unit, out


def _wait_marker(run, path, unit):
    for _ in range(60):
        result = run.fleet.sh('gateway', f'test -e {path} && exit 0; systemctl is-active --quiet {unit} && exit 1; '
                             f'test -e {path} || exit 2', read=True, timeout=5)
        if result.returncode == 0:
            return
        if result.returncode != 1:
            break
        time.sleep(0.25)
    raise steps.Infra(f'relay: NATS tap failed before {path.rsplit(".", 1)[-1]}')


def check_wire(run, state, transition, expected, finish):
    unit, out = state['tap']
    if finish:
        if run.fleet.sh('gateway', f'touch {out}.stop', timeout=10).returncode:
            raise steps.Infra('relay: could not request the NATS tap drain')
        _wait_marker(run, out + '.done', unit)
    elif run.fleet.sh('gateway', f'systemctl is-active --quiet {unit}', timeout=10, read=True).returncode:
        raise steps.Infra('relay: NATS tap ended before replay')
    captured = run.fleet.sh('gateway', f'cat {out}', timeout=30, read=True)
    if captured.returncode:
        raise steps.Infra('relay: missing NATS tap output')
    ids, bad = tap_ids(captured.stdout)
    _evidence(run, 'relay-wire', {'transition': transition, 'expected': expected, 'observed': ids,
                                  'unreadable': bad, 'drained': finish})
    if bad or ids != expected:
        return [f'{transition}: expected wire IDs {expected}, observed {ids}, unreadable records {bad}']
    return []


@registry.step('technician_restart', ('act',), {'relay', 'instance'}, lock='global')
def technician_restart(run, args):
    """Restart only under the live tap. The replay transition verifies the approval on the wire."""
    state = _state(run, args['relay'])
    instance = int(args['instance'])
    if instance != state['instance'] or 'tap' not in state:
        raise steps.Infra('technician_restart: no active capture for this Instance')
    host, port = _published(run, state, instance)
    done = run.fleet.sh(NODE, 'systemctl restart orbit-agent.service', timeout=90)
    if done.returncode:
        return [f'technician_restart: restart exited {done.returncode}']
    if not _wait_links(run, host, port, True, 90):
        return [f'technician_restart: the Technician did not reconnect to the Station at {host}:{port}']
    return []


STATION_NAMES = ('thread', 'run', 'input', 'approval', 'first', 'second')


@registry.step(
    'station_requests', ('act', 'expect'), {'relay', 'instance'}, {'as', 'expect_open', 'until_seconds'},
    lock='global',
    binds=lambda args: tuple(f"{args['as']}.{key}" for key in STATION_NAMES) if args.get('as') else ())
def station_requests(run, args):
    """What the Station holds open now. With `as`, wait until it holds one question and one approval together and
    save their thread, run, request IDs and wait event IDs (question first); with `expect_open`, the open set
    must be exactly that."""
    state = _state(run, args['relay'])
    instance = int(args['instance'])
    if args.get('as'):
        deadline = time.monotonic() + float(args.get('until_seconds', 900))
        while True:
            rows = _station(run, state, instance, 'open')['open']
            pair, problems = station_pair(rows)
            if pair or time.monotonic() > deadline:
                break
            time.sleep(5)
        _evidence(run, 'station-requests', {'open': rows, 'problems': problems})
        if problems:
            return [f'station_requests: {problem}' for problem in problems]
        for key, value in pair.items():
            run.names[f"{args['as']}.{key}"] = value
        return []
    rows = _station(run, state, instance, 'open')['open']
    got = {row['request_id']: row['kind'] for row in rows}
    _evidence(run, 'station-requests', {'open': rows})
    return open_problems('station', got, _open_arg(args))


@registry.step('station_answer', ('act',), {'relay', 'instance', 'thread', 'request'}, lock='global')
def station_answer(run, args):
    """Answer a pending question at the Station, as a person in Conn would."""
    state = _state(run, args['relay'])
    reply = _station(run, state, int(args['instance']), 'answer', '--thread', str(args['thread']),
                     '--request', str(args['request']))
    _evidence(run, 'station-answer', reply)
    return [] if reply.get('answered') == str(args['request']) else ['station_answer: the Station did not answer it']


@registry.step('hub_requests', ('expect',), {'task', 'expect_open'}, {'ended', 'run'}, lock='read')
def hub_requests(run, args):
    """The open requests the Hub keeps for the task's accepted turn must be exactly `expect_open`. With `ended`, the
    task has ended and the Hub keeps no workflow for it, so it holds no request at all."""
    query = f"SELECT state FROM task_workflows WHERE task_id = {int(args['task'])}"
    done = run.fleet.sh('gateway', shlex.join(['python3', '-c', steps.SQLITE_HELPER, '/var/lib/orbit/gateway.db',
                                               query]), timeout=30, read=True)
    if done.returncode:
        raise steps.Infra(f'hub_requests: {done.stderr.strip()[-200:]}')
    rows = json.loads(done.stdout or '[]')
    if args.get('ended'):
        _evidence(run, 'hub-requests', {'task': args['task'], 'workflows': len(rows), 'ended': True})
        problems = [] if not rows else [f"hub_requests: ended task {args['task']} still has a workflow"]
        return problems + (['hub_requests: an ended task expects no open request'] if _open_arg(args) else [])
    if len(rows) != 1:
        return [f"hub_requests: task {args['task']} has {len(rows)} workflows"]
    try:
        got = hub_open_requests(rows[0]['state'], args.get('run'))
    except (ValueError, KeyError, TypeError) as error:
        return [f'hub_requests: {error}']
    want = _open_arg(args)
    _evidence(run, 'hub-requests', {'task': args['task'], 'open': got, 'expect_open': want})
    return open_problems('hub', got, want)
