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
        with closing(http.client.HTTPSConnection('10.231.0.1', 18443, timeout=10, context=tls)) as http:
            http.request(method, path, headers=headers)
            response = http.getresponse()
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
            env.update(ORBIT_SWAMP_ADDRESS='10.231.0.1', ORBIT_SWAMP_CA_PATH=str(work / 'keys/swamp.orbit.crt'),
                       ORBIT_SWAMP_RUN_TOKEN='fixture-local', ORBIT_SWAMP_READ_TOKEN='fixture-local')
            launch('swamp', [SWAMP, 'serve', '--repo-dir', native, '--host', '10.231.0.1', '--port', '443',
                             '--auth-mode', 'none', '--no-schedule', '--trusted-hosts', 'swamp.orbit',
                             '--cert-file', work / 'keys/swamp.orbit.crt', '--key-file', work / 'keys/swamp.orbit.key'],
                   process_env=swamp_env, cwd=native, exe=SWAMP)

            def swamp_ready():
                return subprocess.run(['curl', '--noproxy', '*', '--silent', '--fail', '--max-time', '1',
                                       '--cacert', work / 'keys/swamp.orbit.crt',
                                       '--resolve', 'swamp.orbit:443:10.231.0.1', 'https://swamp.orbit/ready'],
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
            raise RuntimeError('The shared immutable Rust launch contract is pending')
        launch('queue', [*cli, 'artisan', 'queue:work', 'database', '--queue=operation-starts,operations-prompt',
                         '--sleep=1', '--tries=1', '--timeout=120', '-v'], exe=PHP)
        launch('observer', [*helper, 'watch'], exe=PHP)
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
        run_id = json.loads(record[0]['state'])['swamp_run_id']
        assert record[0]['dispatched_at'] and str(uuid.UUID(run_id)) == run_id
        history_list = json.loads(capture([SWAMP, 'workflow', 'history', 'list', '--json'],
                                         process_env=swamp_env, cwd=native))
        save(attempt / 'product-history-after.json', history_list)
        history = json.loads(capture([SWAMP, 'workflow', 'history', 'get', run_id, '--json'],
                                    process_env=swamp_env, cwd=native))
        save(attempt / 'product-history.json', history)
        assert history['id'] == run_id and history['status'] == 'succeeded', history
        assert history['workflowName'] == WORKFLOW, history
        assert sum(item['workflowName'] == WORKFLOW for item in history_list['results']) == 1, history_list
        job = next(item for item in history['jobs'] if item['name'] == 'exporter')
        proof = next(item for item in job['steps'] if item['name'] == 'Prove the exporter state')
        assert proof['status'] == 'succeeded', proof
        assert all(step['status'] == 'skipped' for step in job['steps'] if step is not proof), job
        assert all(item['id'] == run_id for item in history_list['results']), history_list
        assert not any(step.get('dataArtifacts') for step in job['steps'] if step is not proof), job
        wire = rows(attempt / 'swamp-wire.jsonl')
        methods = Counter(call['method'] for call in wire)
        starts = [call for call in wire if call['method'] == 'workflow.run']
        assert len(starts) == 1 and starts[0]['workflow_or_id'] == WORKFLOW and starts[0]['operation_id'] == 1, wire
        assert starts[0]['start_key'] == 'operation:1', starts
        assert methods['workflow.history.get'] >= 1, wire
        assert all(call['workflow_or_id'] == run_id for call in wire
                   if call['method'] in {'workflow.history.get', 'run.attach'}), wire
        bus = [json.loads(line) for line in (work / 'bus.log').read_text().splitlines() if line.startswith('{')]
        save(attempt / 'bus.json', bus)
        assert bus == [], bus
        save(attempt / 'counts.json', {'http_delete': 2, 'http_get': len(calls) - 2, 'notices': len(notices),
                                      'notice_channels': dict(Counter(row['channel'] for row in notices)),
                                      'stock_native_methods': dict(methods), 'stock_native_root_run_id': run_id,
                                      'stock_native_nested_runs': 0, 'signed_host_orders': 0, 'executor_receipts': 0,
                                      'host_workflow_steps': 0})
    # Outside the measurement, put back the starting preference before disposing of the owned database.
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.execute("update settings set value='enabled' where scope_type='node' and scope_id=2"
                     " and key='metrics.exporter.preference'")
    restored = json_helper('preference')
    save(attempt / 'preference-restored.json', restored)
    assert restored == before, restored
    shutil.copyfile(work / 'fpm-access.log', attempt / 'gateway-access.log')
    assert all(str(front) in line for line in (attempt / 'gateway-access.log').read_text().splitlines())
    print('owner=stock open_202=yes canonical_input=yes compact_get=yes stable_target=yes replayed_without_start=yes '
          'preference_only=yes preference_restored=yes redacted_both_channels=yes stock_workflow_start=1 '
          'registered_terminal_found=yes host_work=0')


if __name__ == '__main__':
    if sys.argv[1] == 'namespaces-gone':
        namespaces_gone(Path(sys.argv[2]))
    else:
        assert sys.argv[1] == 'run'
        run(sys.argv[2], Path(sys.argv[3]))
