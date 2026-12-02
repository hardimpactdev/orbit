"""Collect public API, live bus, independent host and engine journal observations."""
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time
import urllib.request
import uuid

D, owner, phase = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
BASE = 'https://10.231.0.1:18443/api/v1'
POLL = 2
LIMIT = 180


def emit(data):
    print(json.dumps(data, sort_keys=True), flush=True)


def request(path, timeout=8, source='10.231.0.1', post=False, request_id=None):
    command = ['curl', '--noproxy', '*', '--silent', '--show-error', '--max-time', str(timeout),
               '--interface', source, '--cacert', str(D / 'routing/cert'), '-H', 'Accept: application/json',
               '-w', '\n%{http_code}', BASE + path]
    if post:
        command.extend(['-H', 'Content-Type: application/json', '-H', f'X-Orbit-Request-Id: {request_id}',
                        '-H', 'Idempotency-Key: pc-' + D.name, '--data', '{}'])
    raw, status = subprocess.check_output(command, text=True).rsplit('\n', 1)
    return int(status), json.loads(raw)


def info(path):
    with urllib.request.urlopen('http://127.0.0.1:18222/' + path, timeout=4) as response:
        return json.load(response)


def consumers():
    return {c['name']: {k: c[k] for k in ('delivered', 'ack_floor', 'num_ack_pending', 'num_redelivered')}
            for account in info('jsz?accounts=true&streams=true&consumers=true')['account_details']
            for stream in account['stream_detail'] for c in stream.get('consumer_detail', [])
            if c['name'] in ('gateway-engine', 'gateway-receipts', 'node-2')}


def connections():
    rows = info('connz?subs=detail&auth=true')['connections']
    return [{'ip': conn['ip'], 'user': conn.get('authorized_user'), 'name': conn.get('name'),
             'subjects': [s['subject'] for s in conn.get('subscriptions_list_detail', [])]}
            for conn in rows]


def db_rows(sql, parameters=()):
    with sqlite3.connect(D / 'gateway.sqlite', timeout=5) as db:
        db.row_factory = sqlite3.Row
        return [dict(row) for row in db.execute(sql, parameters)]


def traces(file, prefix):
    return [json.loads(line[len(prefix):]) for line in file.read_text().splitlines() if line.startswith(prefix)]


def auth():
    subs = ['orbit.gw.receipts', 'orbit.gw.engine', '$SYS.REQ.USER.AUTH']
    peers = connections()
    durable = consumers()
    handlers = [row for row in peers if row['name'] != 'process-start-observer']
    only_php = [sum(subject in row['subjects'] for row in handlers) for subject in subs] == [1, 1, 1]
    only_php = only_php and any(all(s in row['subjects'] for s in subs) for row in handlers)
    result = {'only_php_subscriber': only_php, 'connections': peers, 'durables_before': durable,
              'nodes': db_rows('select id,name,wireguard_ip,status from nodes where id in (1,2)'),
              'node_access': db_rows('select * from node_access'),
              'public_ingress': str((D / 'routing/Caddyfile').read_text().split('root * ')[1].splitlines()[0]),
              'executor_public_key_sha256': hashlib.sha256((D / 'keys/gateway.pub').read_bytes()).hexdigest()}
    if owner == 'rust':
        for process in ('server', 'worker'):
            pid = (D / f'{process}.pid').read_text().strip()
            exe = Path(f'/proc/{pid}/exe')
            result[process] = {'pid': int(pid), 'path': str(exe.resolve()), 'sha256': hashlib.sha256(exe.read_bytes()).hexdigest()}
    (D / 'before-bus.json').write_text(json.dumps(durable))
    emit(result)


def host():
    observed = dict(line.split('=', 1) for line in (D / f'{phase}.txt').read_text().splitlines())
    if phase == 'before':
        expected = observed == dict(LoadState='loaded', ActiveState='inactive', UnitFileState='disabled', MainPID='0',
                                    InvocationID=observed.get('InvocationID', ''))
    else:
        expected = (observed['LoadState'], observed['ActiveState'], observed['UnitFileState']) == ('loaded', 'active', 'enabled')
        expected = (expected and int(observed['MainPID']) > 0 and bool(re.fullmatch('[a-f0-9]{32}', observed['InvocationID']))
                    and set(observed['InvocationID']) != {'0'}
                    and f"InvocationID={observed['InvocationID']}" not in (D / 'before.txt').read_text().splitlines())
    emit({'ssh': observed, f'{phase}_ok': expected,
          'catalog_before': db_rows('select id,owner_id,name,runtime,desired_state,status from processes where id=1') if phase == 'before' else [],
          'no_competitors_or_endpoints': phase != 'before' or (
              not db_rows("select id from operations where target_type='process' and target_id=1")
              and not db_rows('select id from instance_node_service_targets where process_id=1')
              and not db_rows('select 1 from route_custom_proxies where process_id=1'))})


def act():
    identity = str(uuid.uuid4())
    status, payload = request('/processes/1/start', post=True, request_id=identity)
    accepted = time.monotonic()
    emit({'http': status, 'request_id': identity, 'accepted_meta': payload.get('meta'), 'accepted': payload.get('data'),
          'error': payload.get('error'), 'poll_interval_seconds': POLL, 'poll_limit_seconds': LIMIT})
    if status != 202:
        return
    operation = int(payload['data']['id'])
    (D / 'operation').write_text(str(operation))
    samples = []
    next_poll = accepted + POLL
    terminal = None
    while next_poll < accepted + LIMIT:
        time.sleep(max(0, next_poll - time.monotonic()))
        remaining = accepted + LIMIT - time.monotonic()
        if remaining <= 0:
            break
        http, result = request(f'/operations/{operation}', timeout=min(remaining, 8))
        elapsed = (time.monotonic() - accepted) * 1000
        state = result.get('data', {}).get('status')
        samples.append({'http': http, 'status': state, 'elapsed_ms': round(elapsed, 2)})
        if http == 200 and state in ('succeeded', 'failed', 'cancelled', 'interrupted'):
            terminal = result['data']
            break
        next_poll += POLL
    http, listing = request('/processes?target_type=node&target_id=2')
    matching = [row for row in listing.get('data', []) if row['id'] == 1]
    success = (terminal is not None and terminal['status'] == 'succeeded'
               and terminal['result'] == {'ready': True, 'state': 'active'}
               and terminal['kind'] == 'process.start' and terminal['id'] == operation)
    public = http == 200 and len(matching) == 1 and (matching[0]['status'], matching[0]['desired_state']) == ('active', 'running')
    emit({'terminal': terminal, 'public_process': matching, 'polls': samples, 'terminal_ok': success,
          'public_list_ok': public, 'accepted_to_terminal_ms': samples[-1]['elapsed_ms'] if terminal else None})


def deliveries():
    if not (D / 'operation').is_file():
        emit({'deliveries_ok': False, 'collector_status': 'no accepted Operation to correlate'})
        return
    operation = int((D / 'operation').read_text())
    opstep = f'{operation}:converge'
    end = time.monotonic() + 24
    while True:
        tap = [json.loads(line) for line in (D / 'tap.log').read_text().splitlines() if line.startswith('{')]
        engine_events = [row for row in tap if row['via'] == 'jetstream' and row['body'].get('operation') == operation]
        monitor = consumers()
        if any(row['subject'] == 'orbit.engine.deadline' for row in engine_events) and all(c['num_ack_pending'] == 0 for c in monitor.values()):
            break
        if time.monotonic() > end:
            break
        time.sleep(.25)
    deliveries = [json.loads(line) for line in (D / 'delivery.log').read_text().splitlines() if line.startswith('{')]
    orders = [row for row in deliveries if row['subject'] == 'orbit.node.2.orders' and row['body'].get('operation') == opstep]
    receipts = [row for row in deliveries if row['sid'] == 2 and row['subject'] == 'orbit.receipts.2' and row['body'].get('line', {}).get('operation') == opstep]
    events = [row for row in deliveries if row['subject'] in ('orbit.engine.start', 'orbit.engine.deadline') and row['body'].get('operation') == operation]
    row = db_rows("select id,status,lock_key,request_id,input,state from operations where id=?", (operation,))[0]
    row['input'], row['state'] = json.loads(row['input']), json.loads(row['state'])
    steps = db_rows('select * from operation_engine_steps where operation_id=?', (operation,))
    runtime = []
    ingress = []
    if owner == 'rust':
        runtime = traces(D / 'worker.log', 'engine-delivery ')
        ingress = traces(D / 'routing/rust.log', 'family-ingress ')
    expected_input = {'unit': 'orbit-process-1-chart-worker.service', 'state': 'running', 'strict': True, 'enabled': True, 'budget_ms': 20000}
    order_ok = (len(orders) == 1 and orders[0]['signature_verified'] and orders[0]['body']['action'] == 'systemd.unit.ensure'
                and orders[0]['body']['target'] == '2:process-1' and orders[0]['body']['node'] == '2'
                and orders[0]['body']['input'] == expected_input)
    nonce = orders[0]['body']['nonce'] if order_ok else None
    receipt_ok = (len(receipts) == 1 and receipts[0]['body']['line']['status'] == 'applied'
                  and receipts[0]['body']['line']['changes'] == 2 and str(receipts[0]['body']['node']) == '2'
                  and f'Nats-Msg-Id: {nonce}' in receipts[0]['headers']
                  and receipts[0]['body']['line']['target'] == '2:process-1'
                  and receipts[0]['body']['line']['action'] == 'systemd.unit.ensure')
    saw_owner = row['state']['engine'].get('owner', 'php')
    edges = [row['subject'] for row in engine_events]
    journal_ok = len(steps) == 1 and (steps[0]['name'], steps[0]['sends'], steps[0]['status'], steps[0]['output']) == ('converge', 1, 'done', '2')
    journal_ok = journal_ok and bool(steps[0]['first_order_expires_ms']) and row['lock_key'] is None
    journal = [json.loads(line) for line in (D / 'executor-journal.jsonl').read_text().splitlines() if line.strip()]
    journal = [entry for entry in journal if entry.get('operation') == opstep]
    journal_ok = (journal_ok and [entry['record'] for entry in journal] == ['seen', 'open', 'done']
                  and all(entry.get('nonce') == nonce for entry in journal)
                  and journal[1]['input'] == expected_input and journal[2]['outcome'] == {'status': 'applied', 'changes': 2})
    owner_ok = saw_owner == owner and (owner == 'php' or (
        ingress == [['POST', '/api/v1/processes/1/start', '10.231.0.1', 202]] and sorted(runtime) == sorted([
            ['orbit.engine.start', operation, 204], ['receipt', 2, opstep, 204], ['orbit.engine.deadline', operation, 204]])))
    expected_events = ['orbit.engine.start', 'orbit.engine.deadline']
    durable_ok = (edges == expected_events and [event['subject'] for event in events] == expected_events
                  and set(monitor) == {'gateway-engine', 'gateway-receipts', 'node-2'}
                  and all(c['num_ack_pending'] == c['num_redelivered'] == 0 for c in monitor.values())
                  and [monitor[c]['ack_floor']['consumer_seq'] for c in ('gateway-engine', 'gateway-receipts', 'node-2')] == [2, 1, 1]
                  and all(event['ack'].split('.')[4] == '1' for event in [*events, *receipts]))
    emit({'orders': orders, 'receipts': receipts, 'steps': steps, 'operation': row, 'engine_events': engine_events,
          'actual_engine_deliveries': events, 'executor_journal': journal, 'durable_ok': durable_ok,
          'deliveries_ok': order_ok and receipt_ok and journal_ok and owner_ok and durable_ok,
          'order_ok': order_ok, 'receipt_ok': receipt_ok, 'journal_ok': journal_ok, 'owner_ok': owner_ok,
          'php_fpm_access': (D / 'routing/fpm-access.log').read_text().splitlines(),
          'private_worker': runtime, 'private_ingress': ingress, 'durables_after': monitor,
          'connections_after': connections()})


{'auth': auth, 'before': host, 'after': host, 'act': act, 'deliveries': deliveries}[phase]()
