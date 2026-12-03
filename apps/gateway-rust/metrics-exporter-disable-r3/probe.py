#!/usr/bin/env python3
"""Exercise the ordinary HTTPS endpoint and collect each observation at its source."""

from collections import Counter
from contextlib import ExitStack, closing
from datetime import datetime
import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import ssl
import subprocess
import sys
import time
import uuid

PROOF = Path(__file__).resolve().parent
BASE = PROOF.parent
PHP = Path('/usr/bin/php').resolve()
SWAMP = Path('/usr/local/bin/swamp').resolve()
NATS = Path('/home/orbit/fw-proof/bundles/int-78bce7ff1212/artifacts/nats-server')
STOCK = '0517c52bf0120bfbaa7bc8259ae76aa00abf86a4'
KIND = 'metrics.exporter_disable'
WORKFLOW = 'operation-metrics-exporter-disable'
PATH = '/api/v1/metrics/exporters/2'
OPERATION = '/api/v1/operations/1'
SUMMARY_INPUT = {
    'exporter_node_id': 2, 'enabled': False, 'exporter_address': '10.231.0.2',
    'metrics_address': None, 'runtime': None, 'service': None,
}
SCRAPE_WAIT = ['timeout', '60', 'sh', '-c',
               'until body=$(curl -fs "$1") && ! printf %s "$body" | grep -qF -- "$2"; do sleep 1; done; printf %s "$body"',
               'scrape-wait', 'http://127.0.0.1:9090/api/v1/targets?state=active', '"10.231.0.2:9100"']
RESULT = {'node_id': 2, 'status': 'disabled', 'preference_only': True}


def save(path, data):
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + '\n')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def wait(check, timeout=12):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise RuntimeError(f'Readiness/settlement timed out at {check.__code__.co_filename}:{check.__code__.co_firstlineno}')


def stop(process):
    if process.poll() is not None:
        return
    os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(4)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait(4)


def namespaces_gone(path):
    if not path.exists():
        return
    expected = set(path.read_text().splitlines())
    for item in Path('/proc').glob('[0-9]*/ns/net'):
        try:
            assert os.readlink(item) not in expected, f'Live fixture namespace at {item}'
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue


def setup_database(db, host_type, host_key, fingerprint):
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.executescript("""
            PRAGMA foreign_keys=ON;
            INSERT INTO nodes (id,name,status,platform,public_ssh_host,wireguard_ip,user)
                VALUES (1,'fixture-gateway','active','linux','10.231.0.1','10.231.0.1','orbit');
            INSERT INTO node_roles (node_id, role, status)
                VALUES (1,'gateway','active'),(1,'swamp','active');
            INSERT INTO settings (scope_type,scope_id,key,value)
                VALUES ('node',2,'metrics.exporter.preference','enabled');
            CREATE TABLE proof_sequences (id INTEGER, sequence INTEGER, status TEXT, current_step TEXT);
            CREATE TRIGGER proof_new AFTER INSERT ON operations BEGIN
                INSERT INTO proof_sequences VALUES(new.id,new.sequence,new.status,new.current_step);
            END;
            CREATE TRIGGER proof_changed AFTER UPDATE ON operations WHEN new.sequence != old.sequence BEGIN
                INSERT INTO proof_sequences VALUES(new.id,new.sequence,new.status,new.current_step);
            END;
        """)
        conn.execute("""
            INSERT INTO nodes (id,name,status,platform,public_ssh_host,wireguard_ip,user,
                ssh_host_key_type,ssh_host_key,ssh_host_fingerprint)
            VALUES (2,'fixture-exporter','active','linux','10.231.0.2','10.231.0.2','root',?,?,?)
        """, (host_type, host_key, fingerprint))


def sqlite_rows(db, statement):
    with closing(sqlite3.connect(f'{db.as_uri()}?mode=ro', uri=True)) as conn:
        conn.row_factory = sqlite3.Row
        return [dict(row) for row in conn.execute(statement)]


def verify_operation(operation, full, worker_pub, host_line):
    assert (operation['id'], operation['kind'], operation['target_type'], operation['target_id'],
            operation["attempts"]) == (1, KIND, "metrics", 2, 0), operation
    expected = SUMMARY_INPUT
    if full:
        expected = {**expected, 'scrape_wait': SCRAPE_WAIT, 'ssh_execution': {
            'control_node_id': 1, 'identity_file': '/etc/orbit/swamp-role-worker/ssh-identity',
            'public_key': worker_pub, 'target': {'name': 'target', 'node_id': 2, 'host': '10.231.0.2',
                                                 'user': 'root', 'port': 22, 'host_keys': [host_line]},
        }}
    assert operation['input'] == expected, operation['input']


def verify_notices(notices, sequences, terminal, owner):
    expected_fields = {'id', 'kind', 'target_type', 'target_id', 'status', 'sequence', 'current_step'}
    by_sequence = {row['sequence']: row for row in sequences}
    for notice in notices:
        assert set(notice) == {'observed_ns', 'channel', 'type', 'id', 'at', 'data'}, notice
        assert set(notice['data']) == expected_fields, notice
        assert notice['id'] == 1 and notice['data']['id'] == 1, notice
        assert notice['data']['kind'] == KIND and notice['data']['target_type'] == 'metrics', notice
        assert notice['data']['target_id'] == 2, notice
        committed = by_sequence[notice['data']['sequence']]
        assert notice['data']['status'] == committed['status'], (notice, committed)
        assert notice['data']['current_step'] == committed['current_step'], (notice, committed)
    created = [row for row in notices if row['type'] == 'operation.created']
    assert len(created) == 1 and created[0]['channel'] == 'private-orbit', created
    assert created[0]['data']['sequence'] == 1 and created[0]['data']['status'] == 'queued', created
    updates = [row for row in notices if row['type'] == 'operation.updated']
    assert all(row['channel'] in {'private-orbit', 'private-operation.1'} for row in updates), updates
    terminal_notices = [row for row in updates if row['data']['sequence'] == terminal['sequence']]
    assert {row['channel'] for row in terminal_notices} == {'private-orbit', 'private-operation.1'}, updates
    if owner == 'stock':
        assert {row['channel'] for row in updates if row['data']['status'] == 'running'} == {
            'private-orbit', 'private-operation.1'
        }, updates
    else:
        assert len(updates) == 2 and len(terminal_notices) == 2, updates


def run(owner, attempt):
    release = BASE / owner
    gateway = release / 'apps/gateway'
    work = attempt / 'runtime'
    assert work.is_dir()
    source = (release / 'source').read_text()
    assert owner != 'stock' or source.splitlines()[0] == f'commit={STOCK}'
    for directory in ('cache', 'keys', 'home', 'tmp', 'storage/logs', 'storage/framework/cache/data',
                      'storage/framework/sessions', 'storage/framework/views'):
        (work / directory).mkdir(parents=True, mode=0o700)
    db = work / 'gateway.sqlite'
    db.touch()
    host_line = ' '.join((work / 'target.pub').read_text().split()[:2])
    host_type, host_key = host_line.split()
    fingerprint = subprocess.check_output(['ssh-keygen', '-lf', work / 'target.pub'], text=True).split()[1]
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-C', 'md3-fixture-worker',
                    '-f', work / 'keys/worker'], check=True, timeout=5)
    worker_pub = (work / 'keys/worker.pub').read_text().strip()
    env = {
        'PATH': os.environ['PATH'], 'HOME': str(work / 'home'), 'TMPDIR': str(work / 'tmp'),
        'APP_ENV': 'testing', 'APP_DEBUG': 'false',
        'APP_URL': 'https://10.231.0.1:18443', 'APP_KEY': 'base64:' + subprocess.check_output(
            ['openssl', 'rand', '-base64', '32'], text=True).strip(),
        'DB_CONNECTION': 'sqlite', 'DB_DATABASE': str(db), 'QUEUE_CONNECTION': 'database',
        'ORBIT_GATEWAY_QUEUE_DRIVER': 'database', 'CACHE_STORE': 'file',
        'LARAVEL_STORAGE_PATH': str(work / 'storage'), 'LOG_CHANNEL': 'stderr',
        'ORBIT_HOME': str(work / 'home'), 'ORBIT_NATS_PORT': '14222',
        'ORBIT_SWAMP_SSH_PUBLIC_KEY': worker_pub,
        'MD3_GATEWAY': str(gateway), 'MD3_OBSERVATIONS': str(attempt),
        **{f'APP_{name.upper()}_CACHE': str(work / f'cache/{name}.php')
           for name in ('config', 'packages', 'services', 'routes', 'events')},
    }
    cli = [PHP, '-d', f'auto_prepend_file={PROOF / "observer.php"}']
    helper = [*cli, PROOF / 'gateway-helper.php']
    executables = {}

    def capture(args, *, process_env=env, cwd=gateway):
        return subprocess.check_output(args, cwd=cwd, env=process_env, timeout=30, text=True)

    def json_helper(*args):
        return json.loads(capture([*helper, *args]))

    def launch(name, args, *, process_env=env, cwd=gateway, exe=None):
        with (work / f'{name}.log').open('wb') as log:
            process = subprocess.Popen(args, cwd=cwd, env=process_env, stdout=log, stderr=subprocess.STDOUT,
                                       stdin=subprocess.DEVNULL, start_new_session=True)
        cleanup.callback(stop, process)
        if exe:
            actual = Path(f'/proc/{process.pid}/exe')
            wait(lambda: process.poll() is None and actual.exists() and actual.samefile(exe))
            executables[name] = {'pid_in_namespace': process.pid, 'path': str(actual.resolve()),
                                 'sha256': digest(actual)}
            save(attempt / 'executables.json', executables)
        return process

    with (work / 'migrate.log').open('wb') as log:
        subprocess.run([PHP, 'artisan', 'migrate', '--force'], cwd=gateway, env=env,
                       stdout=log, stderr=subprocess.STDOUT, check=True, timeout=30)
    packages = Path(env['APP_PACKAGES_CACHE'])
    packages.rename(packages.with_name('original-packages.php'))
    packages.write_text("""<?php
$packages = require __DIR__.'/original-packages.php';
$packages['fixture/metrics-exporter-disable'] = ['providers' => [DisableProofObserver::class]];
return $packages;
""")
    setup_database(db, host_type, host_key, fingerprint)
    before = json_helper('preference')
    save(attempt / 'before.json', before)
    assert before == {'preference': 'enabled', 'managed': True, 'metrics_assignments': 0, 'in_flight_metrics': 0}, before
    assert sqlite_rows(db, 'select id from operations') == []

    def cert(name, san):
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
                        '-nodes', '-days', '1', '-subj', f'/CN={name}', '-addext', f'subjectAltName={san}',
                        '-keyout', work / f'keys/{name}.key', '-out', work / f'keys/{name}.crt'],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=5)

    cert('api', 'IP:10.231.0.1')
    tls = ssl.create_default_context(cafile=str(work / 'keys/api.crt'))
    calls = []

    def request(method, path, expected, key=None):
        request_id = str(uuid.uuid4())
        headers = {'Accept': 'application/json', 'X-Orbit-Request-Id': request_id}
        if key:
            headers['Idempotency-Key'] = key
        started = time.monotonic_ns()
        with closing(http.client.HTTPSConnection('10.231.0.1', 18443, timeout=10, context=tls)) as connection:
            connection.request(method, path, headers=headers)
            response = connection.getresponse()
            body = json.loads(response.read())
            actual_request_id = response.headers.get('X-Orbit-Request-Id')
        calls.append({'method': method, 'path': path, 'status': response.status, 'key': key, 'request_id': request_id,
                      'response_request_id': actual_request_id, 'started_ns': started, 'received_ns': time.monotonic_ns(),
                      'body': body})
        save(attempt / 'http.json', calls)
        assert response.status == expected, body
        assert actual_request_id == request_id == body['meta']['request_id'], body
        return body['data']

    front = gateway / 'public/index.php'
    save(attempt / 'source.json', {'manifest': source, 'source_manifest_sha256': digest(release / 'source.sha256'),
                                   'front': str(front), 'front_sha256': digest(front),
                                   'composer_lock_sha256': digest(gateway / 'composer.lock')})
    key = f'{attempt.parent.name}-{owner}-exporter-disable'
    with ExitStack() as cleanup:
        if owner == 'stock':
            native = work / 'native'
            shutil.copytree(release / 'native-template', native)
            swamp_env = {**env, 'SWAMP_HOME': '/home/orbit/.swamp', 'SWAMP_CONFIG_DIR': '/home/orbit/.config/swamp',
                         'SWAMP_API_KEY_FILE': '/home/orbit/.config/swamp/api-key',
                         'SWAMP_NO_TELEMETRY': '1', 'SWAMP_NO_UPDATE_CHECK': '1'}
            native_before = json.loads(capture([SWAMP, 'workflow', 'history', 'list', '--json'],
                                               process_env=swamp_env, cwd=native))
            save(attempt / 'product-history-before.json', native_before)
            assert not native_before['results']
            cert('swamp.orbit', 'DNS:swamp.orbit')
            env.update(ORBIT_SWAMP_ADDRESS='127.0.0.1', ORBIT_SWAMP_CA_PATH=str(work / 'keys/swamp.orbit.crt'),
                       ORBIT_SWAMP_RUN_TOKEN='fixture-local', ORBIT_SWAMP_READ_TOKEN='fixture-local')
            launch('swamp', [SWAMP, 'serve', '--repo-dir', native, '--host', '127.0.0.1', '--port', '443',
                             '--auth-mode', 'none', '--no-schedule', '--trusted-hosts', 'swamp.orbit',
                             '--cert-file', work / 'keys/swamp.orbit.crt', '--key-file', work / 'keys/swamp.orbit.key'],
                   process_env=swamp_env, cwd=native, exe=SWAMP)

            def swamp_ready():
                return subprocess.run(['curl', '--noproxy', '*', '--silent', '--fail', '--max-time', '1',
                                       '--cacert', work / 'keys/swamp.orbit.crt',
                                       '--resolve', 'swamp.orbit:443:127.0.0.1', 'https://swamp.orbit/ready'],
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0

            wait(swamp_ready, 16)

        capture([*helper, 'bus-seed', work / 'keys'])
        env['ORBIT_NATS_SEED'] = (work / 'keys/account').read_text().strip()
        nats_config = capture([*helper, 'bus-config']).replace('/var/lib/nats', str(work / 'nats'))
        (work / 'nats.conf').write_text(nats_config + '\nhttp: 127.0.0.1:18222\n')
        launch('nats', [NATS, '-c', work / 'nats.conf'], exe=NATS)
        wait(lambda: subprocess.run(['curl', '--noproxy', '*', '-fsS', '--max-time', '1',
                                     'http://127.0.0.1:18222/varz'], stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL).returncode == 0)
        launch('bus', [PHP, PROOF / 'bus-observer.php', work / 'keys'], exe=PHP)
        wait(lambda: 'ready\n' in (work / 'bus.log').read_text())
        if owner == 'rust':
            binary = release / 'rust-gateway'
            pin = read_json(release, 'runtime-pin.json')
            assert digest(binary) == pin['binary_sha256']
            assert source.splitlines()[0] == f"commit={pin['php_source_commit']}"
            socket = work / 'engine.sock'
            env.update(ORBIT_RUST_METRICS_EXPORTER_PREFERENCE='1', ORBIT_RUST_ENGINE_SOCKET=str(socket))
            rust_env = {
                'PATH': env['PATH'], 'HOME': env['HOME'], 'DB_DATABASE': str(db),
                'SPIKE_NATIVE_DB': str(work / 'native.sqlite'), 'SPIKE_NATS_URL': 'nats://10.231.0.1:14222',
                'SPIKE_NATS_SEED_FILE': str(work / 'keys/user'), 'ORBIT_RUST_ENGINE_SOCKET': str(socket),
                'SPIKE_TRACE_ENGINE_DELIVERIES': '1', 'TOKIO_WORKER_THREADS': '2',
            }
            launch('rust-worker', [binary, 'engine:worker'], process_env=rust_env, exe=binary)
            assert executables['rust-worker']['sha256'] == pin['binary_sha256']
            wait(socket.is_socket)
            launch('consumer', [*cli, 'artisan', 'orbit:engine-consume'], exe=PHP)
            wait(lambda: 'consuming receipts and engine events' in (work / 'consumer.log').read_text())
            save(attempt / 'jetstream-before.json', json_helper('jetstream'))
        launch('queue', [*cli, 'artisan', 'queue:work', 'database', '--queue=operation-starts,operations-prompt,operations',
                         '--sleep=1', '--tries=1', '--timeout=120', '-v'], exe=PHP)
        if owner == 'stock':
            launch('observer', [*helper, 'watch'], exe=PHP)
        else:
            launch('scheduler', [*cli, 'artisan', 'schedule:work'], exe=PHP)
        (work / 'fpm.conf').write_text(f"""
[global]
pid={work}/fpm.pid
error_log={work}/fpm-errors.log
[fixture]
listen={work}/fpm.sock
pm=static
pm.max_children=2
clear_env=no
catch_workers_output=yes
php_admin_value[auto_prepend_file]={PROOF}/observer.php
access.log={work}/fpm-access.log
access.format="%f %m %r %s"
""")
        (work / 'Caddyfile').write_text(f"""
{{
    admin off
    auto_https disable_redirects
    persist_config off
}}
https://10.231.0.1:18443 {{
    bind 10.231.0.1
    tls {work}/keys/api.crt {work}/keys/api.key
    root * {gateway}/public
    php_fastcgi unix/{work}/fpm.sock
}}
""")
        launch('fpm', ['/usr/sbin/php-fpm8.5', '-F', '-y', work / 'fpm.conf'], exe=Path('/usr/sbin/php-fpm8.5'))
        launch('caddy', ['/usr/bin/caddy', 'run', '--config', work / 'Caddyfile'], exe=Path('/usr/bin/caddy'))

        def api_ready():
            return subprocess.run(['curl', '--noproxy', '*', '-fsS', '--max-time', '1',
                                   '--cacert', work / 'keys/api.crt', env['APP_URL'] + '/up'],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0

        wait(api_ready)
        fresh = request('DELETE', PATH, 202, key)
        verify_operation(fresh, True, worker_pub, host_line)
        assert fresh['status'] == 'queued' and fresh['sequence'] == 1, fresh
        assert all(fresh[field] is None for field in ('started_at', 'finished_at', 'current_step', 'result')), fresh

        def poll():
            current = request('GET', OPERATION, 200)
            verify_operation(current, False, worker_pub, host_line)
            if current['status'] in {'failed', 'cancelled'}:
                raise RuntimeError(f'Operation ended without success: {current}')
            return current if current['status'] == 'succeeded' else None

        terminal = wait(poll, 45)
        assert terminal['result'] == RESULT, terminal
        times = [datetime.fromisoformat(terminal[field]) for field in ('created_at', 'started_at', 'finished_at')]
        assert times == sorted(times), times
        assert terminal['sequence'] > 1

        replay = request('DELETE', PATH, 202, key)
        verify_operation(replay, True, worker_pub, host_line)
        assert all(replay[field] == terminal[field] for field in ('sequence', 'status', 'created_at', 'started_at',
                                                                  'finished_at', 'result')), replay
        after = json_helper('preference')
        save(attempt / 'after.json', after)
        assert after == {**before, 'preference': 'disabled'}, after
        record = sqlite_rows(db, 'select id,worker,node_id,target_type,target_id,sequence,status,created_at,'
                             'started_at,dispatched_at,finished_at,state,operation_version from operations')
        assert len(record) == 1, record
        save(attempt / 'receipt.json', record[0])
        sequences = sqlite_rows(db, 'select * from proof_sequences order by sequence')
        save(attempt / 'commits.json', sequences)

        def have_terminal_notices():
            found = rows(attempt / 'notices.jsonl')
            channels = {row['channel'] for row in found if row['data']['sequence'] == terminal['sequence']}
            return found if channels == {'private-orbit', 'private-operation.1'} else None

        notices = wait(have_terminal_notices)
        verify_notices(notices, sequences, terminal, owner)
        bus = [json.loads(line) for line in (work / 'bus.log').read_text().splitlines() if line.startswith('{')]
        save(attempt / 'bus.json', bus)
        if owner == 'stock':
            run_id = json.loads(record[0]['state'])['swamp_run_id']
            history_list = json.loads(capture([SWAMP, 'workflow', 'history', 'list', '--json'],
                                             process_env=swamp_env, cwd=native))
            save(attempt / 'product-history-after.json', history_list)
            history = json.loads(capture([SWAMP, 'workflow', 'history', 'get', run_id, '--json'],
                                        process_env=swamp_env, cwd=native))
            save(attempt / 'product-history.json', history)
            counts = verify_stock(attempt)
            assert bus == [], bus
            counts.update(signed_host_orders=0, executor_receipts=0)
        else:
            def acked():
                info = json_helper('jetstream')
                return info if info.get('ack_floor', {}).get('consumer_seq') == 1 else None

            save(attempt / 'jetstream-after.json', wait(acked))
            worker_log = (work / 'rust-worker.log').read_text().splitlines()
            save(attempt / 'worker-deliveries.json',
                 [json.loads(line.split(' ', 1)[1]) for line in worker_log if line.startswith('engine-delivery ')])
            counts = verify_rust(attempt, record[0], sequences, terminal, db)
        save(attempt / 'counts.json', counts)
    shutil.copyfile(work / 'fpm-access.log', attempt / 'gateway-access.log')
    assert all(str(front) in line for line in (attempt / 'gateway-access.log').read_text().splitlines())
    print(f'owner={owner} open_202=yes canonical_input=yes compact_get=yes stable_target=yes replayed_without_start=yes '
          'preference_only=yes redacted_both_channels=yes')
    if owner == 'stock':
        print('stock_workflow_start=1 registered_terminal_found=yes host_work=0')
    else:
        print('local_plan_get=1 logical_start=1 private_event_204=1 host_orders=0 receipts=0 runtime_swamp=0')


def read_json(directory, file):
    return json.loads((directory / file).read_text())


def verify_stock(attempt):
    calls = read_json(attempt, 'http.json')
    fresh, replay = calls[0]['body']['data'], calls[-1]['body']['data']
    terminal = calls[-2]['body']['data']
    full = fresh['input']
    worker_pub = full['ssh_execution']['public_key']
    host_line = full['ssh_execution']['target']['host_keys'][0]
    assert [row['method'] for row in calls] == ['DELETE'] + ['GET'] * (len(calls) - 2) + ['DELETE']
    assert [row['status'] for row in calls] == [202] + [200] * (len(calls) - 2) + [202]
    assert calls[0]['key'] == calls[-1]['key'] and calls[0]['key']
    assert all(row['request_id'] == row['response_request_id'] == row['body']['meta']['request_id'] for row in calls)
    verify_operation(fresh, True, worker_pub, host_line)
    verify_operation(replay, True, worker_pub, host_line)
    for row in calls[1:-1]:
        verify_operation(row['body']['data'], False, worker_pub, host_line)
    assert (fresh['status'], fresh['sequence']) == ('queued', 1), fresh
    assert (terminal['status'], terminal['result']) == ('succeeded', RESULT), terminal
    assert all(replay[field] == terminal[field] for field in ('id', 'sequence', 'status', 'result')), replay
    record = read_json(attempt, 'receipt.json')
    run_id = json.loads(record['state'])['swamp_run_id']
    assert (record['node_id'], record['target_id'], record['target_type']) == (2, 2, 'metrics'), record
    assert record['dispatched_at'] and str(uuid.UUID(run_id)) == run_id
    before = read_json(attempt, 'before.json')
    assert before == {'preference': 'enabled', 'managed': True, 'metrics_assignments': 0, 'in_flight_metrics': 0}
    assert read_json(attempt, 'after.json') == {**before, 'preference': 'disabled'}
    assert read_json(attempt, 'product-history-before.json')['results'] == []
    history_list = read_json(attempt, 'product-history-after.json')['results']
    assert [(item['runId'], item['workflowName']) for item in history_list] == [(run_id, WORKFLOW)], history_list
    history = read_json(attempt, 'product-history.json')
    assert (history['id'], history['status'], history['workflowName']) == (run_id, 'succeeded', WORKFLOW), history
    assert (history['inputs']['operation_id'], history['inputs']['node_id'], history['inputs']['kind'],
            history['inputs']['intent']) == (1, 2, KIND, full), history
    job = next(item for item in history['jobs'] if item['name'] == 'exporter')
    proof = next(item for item in job['steps'] if item['name'] == 'Prove the exporter state')
    assert proof['status'] == 'succeeded', proof
    assert all(step['status'] == 'skipped' for step in job['steps'] if step is not proof), job
    assert not any(step.get('dataArtifacts') for step in job['steps'] if step is not proof), job
    wire = rows(attempt / 'swamp-wire.jsonl')
    methods = Counter(call['method'] for call in wire)
    starts = [call for call in wire if call['method'] == 'workflow.run']
    assert len(starts) == 1 and starts[0]['workflow_or_id'] == WORKFLOW and starts[0]['operation_id'] == 1, wire
    assert starts[0]['start_key'] == 'operation:1', starts
    assert methods['workflow.history.get'] >= 1, wire
    assert all(call['workflow_or_id'] == run_id for call in wire
               if call['method'] in {'workflow.history.get', 'run.attach'}), wire
    notices = rows(attempt / 'notices.jsonl')
    verify_notices(notices, read_json(attempt, 'commits.json'), terminal, 'stock')
    return {'http_delete': 2, 'http_get': len(calls) - 2, 'notices': len(notices),
            'notice_channels': dict(Counter(row['channel'] for row in notices)),
            'stock_native_methods': dict(methods), 'stock_native_root_run_id': run_id,
            'stock_native_nested_runs': 0, 'host_workflow_steps': 0}


def verify_rust(attempt, record, sequences, terminal, db):
    assert (record['node_id'], record['target_id'], record['target_type']) == (2, 2, 'metrics'), record
    assert record['dispatched_at'] is None, record
    assert (record['operation_version'], record['sequence'], terminal['steps']) == (1, 2, []), record
    assert [row['status'] for row in sequences] == ['queued', 'succeeded'], sequences
    assert all(terminal[field] is None for field in ('current_step', 'failed_step', 'current_step_started_at',
                                                     'current_step_observed_at', 'error_code'))
    state = json.loads(record['state'])
    assert 'swamp_start' not in state and state['swamp_run_id'] == 'engine-1', state
    engine = state['engine']
    assert (engine['owner'], engine['observed_preference'], engine['local_plan'],
            engine['budget_seconds'], engine['start_pending']) == (
                'rust', 'disabled', 'metrics.exporter_preference', 600, False), engine
    assert engine['started_ms'] <= engine['finished_ms'] < engine['deadline_ms'], engine
    created = datetime.fromisoformat(terminal['created_at'])
    assert engine['deadline_ms'] == int(created.timestamp() * 1000) + 600_000, engine
    assert not rows(attempt / 'swamp-wire.jsonl')
    calls = rows(attempt / 'private-http.jsonl')
    assert [(row['method'], row['path'], row['status']) for row in calls] == [
        ('GET', '/engine/local-plans', 200), ('POST', '/engine/event', 204),
    ], calls
    assert 'metrics.exporter_preference' in calls[0]['plans'], calls
    stat = db.stat()
    assert calls[0]['store'] == {'device': stat.st_dev, 'inode': stat.st_ino}, calls
    assert (calls[1]['operation'], calls[1]['subject']) == (1, 'orbit.engine.start'), calls
    assert read_json(attempt, 'worker-deliveries.json') == [['orbit.engine.start', 1, 204]]
    wire = read_json(attempt, 'bus.json')
    assert len(wire) == 2 and {row['subscription'] for row in wire} == {1, 3}, wire
    assert all(row['subject'] == 'orbit.engine.start' and row['body'] == {'operation': 1} and
               'Nats-Msg-Id: start-1' in row['headers'] for row in wire), wire
    delivered = next(row for row in wire if row['subscription'] == 3)
    assert delivered['reply'].startswith('$JS.ACK.ENGINE.gateway-engine.'), delivered
    assert read_json(attempt, 'jetstream-before.json')['delivered']['consumer_seq'] == 0
    info = read_json(attempt, 'jetstream-after.json')
    assert info['delivered']['consumer_seq'] == info['ack_floor']['consumer_seq'] == 1, info
    assert all(info[field] == 0 for field in ('num_ack_pending', 'num_pending', 'num_redelivered')), info
    for table in ('operation_engine_steps', 'jobs', 'failed_jobs', 'rust_firewall_notices', 'rust_firewall_starts'):
        assert sqlite_rows(db, f'SELECT count(*) AS count FROM {table}') == [{'count': 0}], table
    notices = rows(attempt / 'notices.jsonl')
    http = read_json(attempt, 'http.json')
    return {'http_delete': 2, 'http_get': len(http) - 2, 'notices': len(notices),
            'notice_channels': dict(Counter(row['channel'] for row in notices)),
            'local_compatibility_get_200': 1, 'logical_start': 1, 'jetstream_publications': 1,
            'jetstream_deliveries': 1, 'jetstream_acknowledgements': 1, 'jetstream_redeliveries': 0,
            'private_event_post_204': 1, 'signed_host_orders': 0, 'executor_receipts': 0, 'runtime_swamp_calls': 0}


def verify_saved_stock(attempt):
    counts = verify_stock(attempt)
    assert (attempt / 'host-before.txt').read_bytes() == (attempt / 'host-after.txt').read_bytes()
    assert 'runtime_absent=yes scope_absent=yes namespaces_absent=yes' in (attempt / 'cleanup').read_text()
    print(json.dumps(counts, sort_keys=True))
    print('original_stock_receipt=yes original_native_terminal=yes host_unchanged=yes cleanup_verified=yes')


def restore(attempt):
    before_path = attempt / 'before.json'
    db = attempt / 'runtime/gateway.sqlite'
    if not db.is_file() or not before_path.is_file():
        return
    before = read_json(attempt, 'before.json')['preference']
    assert before == 'enabled', before
    statement = ("scope_type='node' AND scope_id=2 AND key='metrics.exporter.preference'")
    with closing(sqlite3.connect(db)) as conn, conn:
        result = conn.execute(f'UPDATE settings SET value=? WHERE {statement}', (before,))
        assert result.rowcount == 1, result.rowcount
    restored = sqlite_rows(db, f'SELECT value FROM settings WHERE {statement}')
    assert restored == [{'value': before}], restored
    save(attempt / 'preference-cleanup.json', {'explicit_preference_restored': before})


def compare(stock, rust):
    reference_counts = verify_stock(stock)
    stock_calls = read_json(stock, 'http.json')
    rust_calls = read_json(rust, 'http.json')
    stock_fresh, rust_fresh = [calls[0]['body']['data'] for calls in (stock_calls, rust_calls)]
    stock_get, rust_get = [calls[-2]['body']['data'] for calls in (stock_calls, rust_calls)]
    stable = ['id', 'kind', 'target_type', 'target_id', 'status', 'result', 'attempts', 'cancel_requested']
    assert all(stock_fresh[key] == rust_fresh[key] for key in stable + ['sequence']), (stock_fresh, rust_fresh)
    assert all(stock_get[key] == rust_get[key] for key in stable + ['input']), (stock_get, rust_get)

    def normalize(operation):
        canonical = json.loads(json.dumps(operation['input']))
        del canonical['ssh_execution']['public_key']
        del canonical['ssh_execution']['target']['host_keys']
        return canonical

    assert normalize(stock_fresh) == normalize(rust_fresh)
    for name in ('before.json', 'after.json'):
        assert read_json(stock, name) == read_json(rust, name)
    for leg in (stock, rust):
        assert (leg / 'host-before.txt').read_bytes() == (leg / 'host-after.txt').read_bytes()
    assert not set((stock / 'namespaces').read_text().splitlines()) & set((rust / 'namespaces').read_text().splitlines())
    candidate_counts = read_json(rust, 'counts.json')
    print(json.dumps({'stock': reference_counts, 'candidate': candidate_counts}, sort_keys=True))
    print('paired_full_input=yes paired_compact_terminal=yes paired_readback=yes separate_namespaces=yes')


if __name__ == '__main__':
    if sys.argv[1] == 'namespaces-gone':
        namespaces_gone(Path(sys.argv[2]))
    elif sys.argv[1] == 'verify-saved-stock':
        verify_saved_stock(Path(sys.argv[2]))
    elif sys.argv[1] == 'restore':
        restore(Path(sys.argv[2]))
    elif sys.argv[1] == 'compare':
        compare(Path(sys.argv[2]), Path(sys.argv[3]))
    else:
        assert sys.argv[1] == 'run'
        run(sys.argv[2], Path(sys.argv[3]))
