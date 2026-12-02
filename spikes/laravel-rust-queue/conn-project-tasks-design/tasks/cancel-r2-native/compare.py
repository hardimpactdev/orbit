#!/usr/bin/env python3
import collections
from datetime import datetime
import json
from pathlib import Path
import sys


root = Path(sys.argv[1])


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def one(items):
    item, = items
    return item


def jsonl(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def http(directory, name, status):
    expected_id = (directory / f'{name}.request-id').read_text().strip()
    headers, response = (directory / f'{name}.http').read_bytes().split(b'\r\n\r\n', 1)
    lines = headers.decode().split('\r\n')
    require(lines[0].split()[1] == str(status), f'{directory.name} {name} status {lines[0]}')
    headers = dict((line.lower().split(': ', 1) for line in lines[1:] if ': ' in line))
    require(headers['x-orbit-request-id'] == expected_id.lower(), f'{name} request response header')
    wire = json.loads(response)
    require(wire['meta']['request_id'] == expected_id, f'{name} request response metadata')
    return wire['data'], expected_id


def sql_category(query):
    text = query.lower().replace('"', '')
    verb = 'read' if text.lstrip().startswith(('select', 'pragma', '--')) else 'write'
    if text.startswith(('begin', 'commit', 'rollback')):
        return 'sqlite_transaction'
    for key, names in (
        ('identity', ('pragma database_list',)),
        ('qualification', ('as qualified',)),
        ('insight', ('task_insight_records',)),
        ('relay', ('rust_task_cancel_effects', 'rust_firewall_notices')),
        ('settings', ('settings',)),
        ('activity', ('activity_log',)),
        ('operation', ('operations', 'operation_idempotency_aliases')),
        ('task', ('tasks', 'task_questions', 'task_comments', 'task_reviewed_commits')),
        ('node_version', ('node_roles', 'nodes', 'deprecated_operation_versions')),
    ):
        if any(name in text for name in names):
            return f'{key}_{verb}'
    return f'other_{verb}'


def compare(owner):
    directory = root / owner
    read = lambda name: json.loads((directory / f'{name}.json').read_text())
    seed = read('seed')
    before = read('before')
    after = read('after')
    replayed = read('after-replay')
    require(before['file'] == after['file'] == replayed['file'], 'same file per runtime')
    require(one(before['group'])['status'] == 'todo' and not before['operations'], 'admitted todo fixture')
    require(one(before['group'])['capacity_wait_reason'] == 'task places full', 'capacity wait fixture')

    wire, request_id = http(directory, 'cancel', 202)
    retry, retry_id = http(directory, 'replay', 202)
    shown, _ = http(directory, 'show', 200)
    group_id = seed['group']
    input_data = {'group_id': group_id, 'project_id': seed['project'], 'instance_id': None}
    result = {'group_id': group_id, 'instance_id': None, 'released': True}
    require(wire == retry, 'same keyed 202 projection and Operation ID')
    require(wire['kind'] == 'tasks.cancel' and wire['status'] == 'succeeded' and wire['sequence'] == 2, 'terminal wire receipt')
    require(wire['input'] == input_data and wire['result'] == result and wire['poll_after_seconds'] is None, 'compact initial receipt')
    require(shown['id'] == group_id and shown['status'] == 'cancelled' and shown['capacity_wait_reason'] is None, 'independent group view')
    require([(r['id'], r['status']) for r in shown['subtasks']] == [(seed['open_child'], 'cancelled'), (seed['historical_child'], 'completed')], 'independent children view')

    operation = one(after['operations'])
    require((operation['id'], operation['target_type'], operation['target_id'], operation['sequence']) == (wire['id'], 'task_group', group_id, 2), 'bound Operation identity')
    require((operation['node_id'], operation['request_id'], operation['triggered_by'], operation['operation_version']) == (1, request_id, 'fixture-caller', 1), 'admitted Node, request, caller and version')
    require(operation['lock_key'] is None and operation['attempts'] == 0 and operation['idempotency_key'] == 'ordinary-cancel-r2', 'released fence and keyed receipt')
    require(len(operation['idempotency_fingerprint']) == 64, 'PHP fingerprint retained')
    require(operation['status'] == 'succeeded' and json.loads(operation['input']) == input_data and json.loads(operation['result']) == result, 'persisted wire contract')
    state = json.loads(operation['state'])
    expected_owner = state.pop('task_cancel_writer', None)
    require(expected_owner == ('rust' if owner == 'rust' else None), 'private writer provenance')
    require(state == {'swamp_start': {'key': f"operation:{operation['id']}", 'workflow': 'operation-task-cancel'}}, 'inert stock native start metadata')
    require(operation['parent_operation_id'] is None and json.loads(operation['child_versions']) == [], 'zero registered children on receipt')
    group = one(after['group'])
    require(group['status'] == 'cancelled' and group['ended_at'] and group['settled_at'], 'group lifecycle stamps')
    require(all(group[name] is None for name in ('taskable_id', 'taskable_type', 'reserved_at', 'capacity_wait_reason')), 'clear workspace, wait and reservation')
    require(after['children'][0]['status'] == 'cancelled' and after['children'][0]['settled_at'], 'open child settled')
    require(after['children'][1] == before['children'][1], 'historical terminal child byte parity')
    insight = one(after['insights'])
    require(insight['ended_at'] == group['ended_at'] and json.loads(insight['facts'])['subtasks'] == 2, 'post-commit Task insight from settled facts')
    for key in ('group', 'children', 'operations', 'insights', 'counts'):
        require(after[key] == replayed[key], f'same-key replay leaves {key} unchanged')
    require(set(after['counts'].values()) == {0} and not after.get('effects_pending', 0), 'zero worker activity and drained notices')
    require([row['request_id'] for row in replayed['activity']] == [request_id, retry_id], 'Activity remains per HTTP request')
    require(all(row['status'] == 'succeeded' for row in replayed['activity']), 'successful Activity rows')
    require(not jsonl(directory / 'outbound.jsonl'), 'zero product outbound HTTP or queued dispatch')
    ingress = jsonl(directory / 'ingress.jsonl')
    require([(r['request_id'], r['peer']) for r in ingress] == [(request_id, '10.45.0.2'), (retry_id, '10.45.0.2')], 'ordinary authenticated WireGuard PHP ingress')

    notices = jsonl(directory / 'notices.jsonl')
    notices = [notice for notice in notices if notice['notice']['type'] in ('operation.created', 'operation.updated', 'task_group.updated')]
    operation_notice = {key: wire[key] for key in ('id', 'kind', 'target_type', 'target_id', 'current_step')}
    expected = [
        ('orbit', 'operation.created', operation['id'], {**operation_notice, 'status': 'queued', 'sequence': 1}),
        (f"operation.{operation['id']}", 'operation.updated', operation['id'], {**operation_notice, 'status': 'succeeded', 'sequence': 2}),
        ('orbit', 'operation.updated', operation['id'], {**operation_notice, 'status': 'succeeded', 'sequence': 2}),
        ('orbit', 'task_group.updated', group_id, {**{key: group[key] for key in ('id', 'lines_added', 'lines_deleted', 'line_diff')}, 'status': 'cancelled'}),
    ]
    actual = [(row['channel'], row['notice']['type'], row['notice']['id'], row['notice']['data']) for row in notices]
    require(actual == expected and all(row['request_id'] == request_id for row in notices), 'four redacted ordered original-request notices')
    for row in notices:
        datetime.fromisoformat(row['notice']['at'])

    rust_log = (directory / 'rust.log').read_text().splitlines() if owner == 'rust' else []
    rust_private = [line for line in rust_log if line.startswith('task-cancel-private ')]
    require(rust_private == ([f'task-cancel-private {request_id} 10.45.0.2'] if owner == 'rust' else []), 'one private exchange for the Rust first request')
    php_sql = jsonl(directory / 'sql.jsonl')
    controls = jsonl(directory / 'transactions.jsonl')
    scope_counts = {
        'private_exchanges': len(rust_private),
        'php_cancel_sql': collections.Counter(sql_category(row['query']) for row in php_sql if row['request_id'] == request_id),
        'php_replay_sql': collections.Counter(sql_category(row['query']) for row in php_sql if row['request_id'] == retry_id),
        'php_cancel_tx': collections.Counter(row['event'] for row in controls if row['request_id'] == request_id),
        'rust_sql': collections.Counter(sql_category(line.removeprefix('task-cancel-sql ')) for line in rust_log if line.startswith('task-cancel-sql ')),
    }
    elapsed = {phase: float((directory / f'{phase}.duration').read_text().strip()) for phase in ('cancel', 'show', 'replay')}
    for key in ('created_at', 'started_at', 'finished_at'):
        datetime.fromisoformat(wire.pop(key))
    return {'wire': wire, 'file_pin': after['file'], 'fingerprint': operation['idempotency_fingerprint'], 'notices': actual, 'elapsed_seconds': elapsed, 'counts': scope_counts}


if len(sys.argv) == 3:
    print(json.dumps(compare(sys.argv[2]), sort_keys=True))
else:
    stock, rust = compare('stock'), compare('rust')
    for key in ('wire', 'fingerprint', 'notices'):
        require(stock[key] == rust[key], f'matched {key} parity')
    require(stock['file_pin'] != rust['file_pin'], 'one independently opened store per leg')
    print(json.dumps({'stock': stock, 'rust': rust, 'result': 'passed'}, sort_keys=True))
