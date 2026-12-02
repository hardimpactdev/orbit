#!/usr/bin/env python3
"""One paired Gateway comparison on fresh SQLite stores and disposable local listeners."""

from contextlib import contextmanager, closing
from datetime import datetime
import hashlib
import base64
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import time
import uuid

FIXTURE = Path(__file__).resolve().parent
SCRATCH = Path('/home/agent/analytics-disable-r2')
REFERENCE = '0517c52bf0120bfbaa7bc8259ae76aa00abf86a4'
SOURCE = 'apps/gateway/app/Actions/Analytics/RecordAnalyticsIntentAction.php'
PATH = '/api/v1/instances/1/analytics'
PRIVATE = '/api/v1/analytics-disable-r2'
KEY = 'analytics-detach-existing-binding-without-hosts'


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def sql(path, statement):
    with closing(sqlite3.connect(f'{path.as_uri()}?mode=ro', uri=True)) as db:
        return db.execute(statement).fetchall()


def hashes():
    return {file.name: digest(file) for file in sorted(FIXTURE.iterdir()) if file.is_file()}


def checkout(path):
    def git(*args):
        return subprocess.check_output(['git', *args], cwd=path, text=True).strip()

    assert git('rev-parse', '--show-toplevel') == str(path)
    assert not git('status', '--porcelain', '--untracked-files=no')
    return git('rev-parse', 'HEAD')


def persistence(db):
    return {
        'settings': sql(db, 'select * from settings order by id'),
        'routes': sql(db, 'select * from routes order by id'),
        'targets': sql(db, 'select * from route_targets order by id'),
        'tracking': sql(db, 'select t.* from route_analytics_trackings t join routes r on r.id = t.route_id where r.kind = "analytics_tracking" and t.instance_id = 1'),
    }


def environment(leg, directory):
    home = directory / 'home'
    return {
        'PATH': os.environ['PATH'],
        'HOME': str(home),
        'XDG_CACHE_HOME': str(home / 'cache'),
        'TMPDIR': str(home / 'tmp'),
        'APP_ENV': 'testing',
        'APP_KEY': 'base64:' + (directory.parent / 'key').read_text(),
        'APP_CONFIG_CACHE': str(directory / 'uncached.php'),
        'LARAVEL_STORAGE_PATH': str(home / 'storage'),
        'CACHE_STORE': 'array',
        'QUEUE_CONNECTION': 'database',
        'ORBIT_GATEWAY_QUEUE_DRIVER': 'database',
        'ORBIT_HOME': str(home),
        'DB_DATABASE': str(directory / 'gateway.sqlite'),
        'ANALYTICS_FIXTURE_EVIDENCE': str(directory),
        'BROADCAST_CONNECTION': 'null',
        **({
            'ORBIT_RUST_ANALYTICS_DISABLE_SOCKET': str(directory / 'admit.sock'),
            'ORBIT_RUST_ENGINE_SOCKET': str(directory / 'relay.sock'),
            'SPIKE_ANALYTICS_DISABLE_SOCKET': str(directory / 'admit.sock'),
            'SPIKE_ANALYTICS_DISABLE_GATEWAY': str(ROOTS[leg] / 'apps/gateway'),
            'SPIKE_NATIVE_DB': str(directory / 'native.sqlite'),
            'SPIKE_TRACE_FAMILY_INGRESS': '1',
        } if leg == 'rust' else {}),
    }


def prepare(directory):
    directory.mkdir(mode=0o700)
    (directory / 'key').write_text(base64.b64encode(os.urandom(32)).decode())
    for leg in ROOTS:
        work = directory / leg
        for path in ('home/cache', 'home/tmp', 'home/storage/logs'):
            (work / path).mkdir(parents=True, mode=0o700)
        db = work / 'gateway.sqlite'
        db.touch()
        with (work / 'migrate.log').open('wb') as log:
            subprocess.run(['php', 'artisan', 'migrate', '--force'], cwd=ROOTS[leg] / 'apps/gateway',
                           env=environment(leg, work), stdout=log, stderr=subprocess.STDOUT,
                           check=True, timeout=30)
        with closing(sqlite3.connect(db)) as conn:
            conn.executescript((FIXTURE / 'seed.sql').read_text())
    assert persistence(directory / 'stock/gateway.sqlite') == persistence(directory / 'rust/gateway.sqlite')
    print('matched settings and application Route fixtures prepared')


def pid_identity(pid):
    try:
        # Field 22 is the start ticks. It distinguishes a reused PID from a fixture child.
        return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
    except FileNotFoundError:
        return None


@contextmanager
def process(args, log, gateway, env):
    with log.open('wb') as stream:
        child = subprocess.Popen(args, cwd=gateway, env=env, stdout=stream, stderr=subprocess.STDOUT,
                                 start_new_session=True)
    identity = pid_identity(child.pid)
    (log.with_suffix('.pid')).write_text(f'{child.pid} {identity}')
    try:
        yield child
    finally:
        if child.poll() is None:
            os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=3)


def wait_until(check, child):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline and child.poll() is None:
        if result := check():
            return result
        time.sleep(0.05)
    raise RuntimeError(f'Fixture process failed readiness. See logs for PID {child.pid}.')


def request(port, method, path, key=None, expected=200):
    request_id = str(uuid.uuid4())
    headers = {'Accept': 'application/json', 'X-Orbit-Request-Id': request_id}
    if key:
        headers['Idempotency-Key'] = key
    with closing(HTTPConnection('127.0.0.1', port, timeout=18)) as http:
        http.request(method, path, headers=headers)
        response = http.getresponse()
        data = json.loads(response.read())
        assert response.status == expected, data
        assert response.headers['X-Orbit-Request-Id'] == request_id
        assert data['meta']['request_id'] == request_id
        return data['data'], request_id


def normalized(data, id_):
    result = dict(data)
    assert result.pop('id') == id_
    timestamps = [datetime.fromisoformat(result.pop(field))
                  for field in ('created_at', 'started_at', 'finished_at')]
    assert timestamps == sorted(timestamps)
    return result


def compare_leg(leg, work, rust=None):
    db = work / 'gateway.sqlite'
    before = persistence(db)
    assert before['tracking'] == [] and len(before['routes']) == 1
    assert sql(db, 'select count(*) from operations') == [(0,)]
    binding = next(row for row in before['settings'] if row[1:4] == ('gateway', 0, 'analytics.site.1'))
    log = work / 'php.log'
    gateway = ROOTS[leg] / 'apps/gateway'
    env = environment(leg, work)
    with process(['php', '-S', '127.0.0.1:0', str(FIXTURE / 'gateway.php')], log, gateway, env) as php:
        port = int(wait_until(lambda: re.search(r'127\.0\.0\.1:(\d+)\) started', log.read_text()), php)[1])
        start = time.monotonic()
        full, request_id = request(port, 'DELETE', PATH, KEY, 202)
        duration = time.monotonic() - start
        op = full['id']
        compact, _ = request(port, 'GET', f'/api/v1/operations/{op}')
        replay, _ = request(port, 'DELETE', PATH, KEY, 202)
        view, _ = request(port, 'GET', PATH)
        assert replay == full
        assert view['hosts'] == [] and view['enabled'] is False
        sources = rows(work / 'gateway.jsonl')
        assert len(sources) == 4 and all(owner == sources[0] for owner in sources)
        assert sources[0] == {'pid': php.pid, 'source': str(ROOTS[leg] / SOURCE),
                              'sha256': digest(ROOTS[leg] / SOURCE)}

    assert full['status'] == compact['status'] == 'succeeded'
    assert full['sequence'] == compact['sequence'] == 2
    assert full['result'] == {'ready': True, 'enabled': False, 'detached': True,
                              'domain': 'previous.example.test', 'timezone': 'Europe/Amsterdam'}
    assert full['input']['previous_binding'] == binding[4]
    assert full['input']['owner']['id'] == 1
    assert full['input']['dns_node_ids'] == [1, 4]
    assert full['input']['participant_node_ids'] == [3]
    assert full['input']['tracking']['dns_node_ids'] == []
    assert full['input']['native_disable']['dns'] == []
    assert compact['input'] == {key: value for key, value in full['input'].items()
                                if value is None or isinstance(value, (str, bool, int, float))}
    assert persistence(db) == {**before, 'settings': [row for row in before['settings'] if row != binding]}
    assert sql(db, 'select id, worker, node_id, lock_key, operation_version, child_versions, request_id, idempotency_key, dispatched_at, json_type(input, "$.native_disable.nodes") from operations') == [
        (op, 'rust' if rust else None, 3, None, 1, '[]', request_id, KEY, None, 'object')]
    for table in ('operation_steps', 'jobs', 'engine_steps', 'engine_wakeups'):
        if sql(db, f"select name from sqlite_master where type='table' and name='{table}'"):
            assert sql(db, f'select count(*) from {table}') == [(0,)], table

    outbox = []
    if rust:
        assert sql(db, 'select count(*) from rust_firewall_starts') == [(0,)]
        outbox = sql(db, 'select type, fleet, notice from rust_firewall_notices order by id')
        assert [(kind, fleet) for kind, fleet, _ in outbox] == [('operation.created', 1), ('operation.updated', 1)]
        for _ in range(2):
            subprocess.run(['php', str(FIXTURE / 'gateway.php')], cwd=gateway, env=env, check=True, timeout=6)
        assert sql(db, 'select count(*) from rust_firewall_notices') == [(0,)]
        ingress = [json.loads(line.removeprefix('family-ingress ')) for line in (work / 'rust.log').read_text().splitlines()
                   if line.startswith('family-ingress ')]
        assert ingress == [['POST', PRIVATE, '127.0.0.1', 202]]
    assert rows(work / 'outgoing.jsonl') == ([{'method': 'POST', 'path': PRIVATE}] if rust else [])

    notices = rows(work / 'notices.jsonl')
    expected = [('private-orbit', 'operation.created', 'queued', 1),
                (f'private-operation.{op}', 'operation.updated', 'succeeded', 2),
                ('private-orbit', 'operation.updated', 'succeeded', 2)]
    assert len(notices) == len(expected)
    redacted = []
    for notice, (channel, kind, status, sequence) in zip(notices, expected):
        datetime.fromisoformat(notice.pop('at'))
        assert notice == {'channel': channel, 'type': kind, 'id': op,
                          'data': {'id': op, 'kind': 'analytics.disable', 'target_type': 'instance',
                                   'target_id': 1, 'current_step': None, 'status': status, 'sequence': sequence}}
        redacted.append(notice)
    if rust:
        assert [json.loads(data) for _, _, data in outbox] == [redacted[0]['data'], redacted[1]['data']]
    return {'full': normalized(full, op), 'compact': normalized(compact, op), 'tracking_view': view,
            'notices': redacted, 'timeline_seconds': duration, 'gateway': sources[0], 'id': op}


def compare(directory):
    links = json.loads(subprocess.check_output(['ip', '-json', 'link']))
    assert [link['ifname'] for link in links] == ['lo'], 'The proof needs a private loopback network namespace.'
    stock = checkout(ROOTS['stock'])
    candidate = checkout(ROOTS['rust'])
    assert stock == REFERENCE
    binary = Path(os.environ['AR2_BINARY']).resolve()
    manifest = json.loads(Path(os.environ['AR2_BUILD']).read_text())
    assert manifest['source'] == candidate and manifest['sha256'] == digest(binary)
    stock_result = compare_leg('stock', directory / 'stock')
    work = directory / 'rust'
    socket = work / 'admit.sock'
    with process([str(binary), 'serve'], work / 'rust.log', ROOTS['rust'] / 'apps/gateway',
                 environment('rust', work)) as rust:
        wait_until(socket.is_socket, rust)
        binary_owner = Path(f'/proc/{rust.pid}/exe')
        assert binary_owner.resolve() == binary and digest(binary_owner) == manifest['sha256']
        rust_result = compare_leg('rust', work, rust=rust)

    for field in ('full', 'compact', 'tracking_view', 'notices'):
        assert stock_result[field] == rust_result[field], field
    assert stock_result['id'] == rust_result['id']
    report = {'source': {'stock': stock, 'rust': candidate}, 'build': manifest,
              'fixture': hashes(), 'stock': stock_result, 'rust': rust_result}
    (directory.parent / f'{directory.name}.json').write_text(json.dumps(report, indent=2) + '\n')
    print('Analytics Disable pair verified full and compact input, ordered private notices, replay, owner and independent settings and Routes')


def cleanup(directory):
    for record in directory.glob('*/*.pid'):
        pid, identity = record.read_text().split()
        if pid_identity(pid) == identity:
            os.killpg(int(pid), signal.SIGTERM)
            for _ in range(30):
                if pid_identity(pid) != identity:
                    break
                time.sleep(0.1)
            else:
                os.killpg(int(pid), signal.SIGKILL)
                for _ in range(30):
                    if pid_identity(pid) != identity:
                        break
                    time.sleep(0.1)
                else:
                    raise RuntimeError(f'Fixture process {pid} still exists')
    if directory.exists():
        shutil.rmtree(directory)
    assert not directory.exists()
    print(f'{directory.name}: fixture processes and files removed')


if __name__ == '__main__':
    os.umask(0o077)
    action, fixture = sys.argv[1:]
    assert re.fullmatch(r'ar2-[a-z0-9]{1,14}', fixture)
    SCRATCH.mkdir(mode=0o700, exist_ok=True)
    if action != 'cleanup':
        ROOTS = {leg: Path(os.environ[f'AR2_{leg.upper()}']).resolve() for leg in ('stock', 'rust')}
    {'prepare': prepare, 'compare': compare, 'cleanup': cleanup}[action](SCRATCH / fixture)
