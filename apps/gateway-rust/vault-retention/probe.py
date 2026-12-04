"""One stock or Rust retain-published-vault-items leg in a fresh loopback-only namespace."""

import base64
from contextlib import ExitStack
import hashlib
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import subprocess
import sys
import time
import uuid


HERE = Path(__file__).resolve().parent
GATEWAY = ('127.0.0.1', 18443)
VAULT = ('127.0.0.4', 18444)
MONITOR = ('127.0.0.1', 18222)
BODY = b'{"keep_items":true}'
REVISION = '2026-01-02 03:04:05.123456'
CONFIGURATION_KEYS = ['vault.configuration', 'vault.last_error', 'vault.last_synced_at', 'vault.last_verified_at']


def sha256(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def request(address, route, method='GET', headers=None, body=None, source='127.0.0.2'):
    connection = http.client.HTTPConnection(*address, timeout=8, source_address=(source, 0))
    try:
        start = time.monotonic_ns()
        connection.request(method, route, body, headers or {})
        response = connection.getresponse()
        data = response.read()
        return response.status, data, (time.monotonic_ns() - start) / 1e6
    finally:
        connection.close()


def wait(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        try:
            if value := check():
                return value
        except (OSError, sqlite3.OperationalError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    raise RuntimeError(f'not ready: {check.__code__.co_firstlineno}')


def rows(path, sql, *params):
    with sqlite3.connect(path.as_uri() + '?mode=ro', uri=True) as db:
        return db.execute(sql, params).fetchall()


def observe_item(path):
    return rows(path, 'select c.uuid,c.updated_at,c.organization_uuid,l.collection_uuid,c.deleted_at '
                      'from ciphers c join ciphers_collections l on l.cipher_uuid=c.uuid')


def seed_item(path, organization, collection, item):
    with sqlite3.connect(path) as db:
        db.execute('pragma foreign_keys=on')
        owner = str(uuid.uuid4())
        db.execute('insert into users (uuid,created_at,updated_at,email,name,password_hash,salt,password_iterations,akey,'
                   'security_stamp,equivalent_domains,excluded_globals) values (?,?,?,?,?,?,?,?,?,?,?,?)',
                   (owner, REVISION, REVISION, 'fixture@example.invalid', 'Fixture Owner', b'fixture', b'fixture', 100000,
                    'synthetic account key', str(uuid.uuid4()), '[]', '[]'))
        db.execute('insert into organizations (uuid,name,billing_email) values (?,?,?)',
                   (organization, 'Fixture Organization', 'fixture@example.invalid'))
        db.execute('insert into users_organizations (uuid,user_uuid,org_uuid,access_all,akey,status,atype) '
                   "values (?,?,?,1,'synthetic membership key',2,0)", (str(uuid.uuid4()), owner, organization))
        db.execute('insert into collections (uuid,org_uuid,name) values (?,?,?)',
                   (collection, organization, 'Fixture Collection'))
        db.execute('insert into ciphers (uuid,created_at,updated_at,organization_uuid,atype,name,data) '
                   'values (?,?,?,?,1,?,\'{}\')', (item, REVISION, REVISION, organization, 'synthetic published item'))
        db.execute('insert into ciphers_collections (cipher_uuid,collection_uuid) values (?,?)', (item, collection))


def signals_exit(signum, _frame):
    raise SystemExit(128 + signum)


def stop(process):
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(3)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()


def launch(stack, directory, name, args, env, cwd):
    log = stack.enter_context((directory / (name + '.log')).open('wb'))
    process = subprocess.Popen(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=log,
                               stderr=subprocess.STDOUT, start_new_session=True)
    stack.callback(stop, process)
    return process


def bus_streams():
    status, result, _ = request(MONITOR, '/jsz?accounts=true&streams=true')
    assert status == 200
    accounts = json.loads(result).get('account_details', [])
    return {stream['name']: stream['state']['messages'] for account in accounts
            if account['name'] == 'ORBIT' for stream in account.get('stream_detail', [])}


def trace_connections(path):
    return [line for line in path.read_text().splitlines() if 'connect(' in line]


def leg(owner, directory, gateway, artifact, rust=None):
    home = directory / 'home'
    db = home / 'gateway.sqlite'
    vault_db = directory / 'vault' / 'db.sqlite3'
    for subdir in ('home/cache', 'home/storage/framework/views', 'home/storage/framework/cache/data',
                   'home/storage/framework/sessions', 'home/storage/logs', 'home/tmp', 'home/xdg', 'private', 'vault'):
        (directory / subdir).mkdir(mode=0o700, parents=True, exist_ok=True)
    notices = directory / 'notices.jsonl'
    notices.touch()
    libraries = str(artifact / 'vault-libs/usr/lib/x86_64-linux-gnu')
    env = {
        'PATH': os.environ['PATH'], 'HOME': str(home), 'ORBIT_HOME': str(home), 'APP_ENV': 'testing',
        'APP_DEBUG': 'false', 'APP_KEY': 'base64:' + base64.b64encode(os.urandom(32)).decode(),
        'APP_URL': 'http://127.0.0.1:18443', 'DB_CONNECTION': 'sqlite', 'DB_DATABASE': str(db),
        'CACHE_STORE': 'array', 'LOG_CHANNEL': 'stderr', 'ORBIT_GATEWAY_QUEUE_DRIVER': 'database',
        'ORBIT_NATS_PORT': '14222', 'ORBIT_SWAMP_ADDRESS': '127.0.0.5:18445',
        'LARAVEL_STORAGE_PATH': str(home / 'storage'), 'FIXTURE_GATEWAY': str(gateway),
        'FIXTURE_NOTICES': str(notices), 'TMPDIR': str(home / 'tmp'), 'XDG_CACHE_HOME': str(home / 'xdg'),
    }
    for kind in ('config', 'packages', 'services', 'routes', 'events'):
        env[f'APP_{kind.upper()}_CACHE'] = str(home / 'cache' / (kind + '.php'))
    if rust:
        env['ORBIT_RUST_FAMILIES'] = 'vault'
        env['ORBIT_RUST_SOCKET'] = str(directory / 'private' / 'vault.sock')

    php = ['php', '-d', f'auto_prepend_file={HERE / "notice-observer.php"}']

    def run(*args):
        return subprocess.check_output([*php, *args], env=env, cwd=gateway, timeout=25)

    def trace(name, *args):
        return ['env', f'LD_LIBRARY_PATH={libraries}', artifact / 'strace-package/usr/bin/strace', '-f', '-qq', '-e', 'trace=connect',
                '-o', directory / (name + '.trace'), *args]

    with ExitStack() as stack:
        vault_env = {**env, 'DATA_FOLDER': str(vault_db.parent), 'WEB_VAULT_ENABLED': 'false',
                     'ROCKET_ADDRESS': VAULT[0], 'ROCKET_PORT': str(VAULT[1]), 'DISABLE_ICON_DOWNLOAD': 'true',
                     'LD_LIBRARY_PATH': libraries}
        vault = launch(stack, directory, 'vaultwarden', [artifact / 'vaultwarden'], vault_env, home)
        wait(lambda: request(VAULT, '/alive')[0] == 200)
        assert sha256(Path(f'/proc/{vault.pid}/exe')) == sha256(artifact / 'vaultwarden')
        organization, collection, item = (str(uuid.uuid4()) for _ in range(3))
        seed_item(vault_db, organization, collection, item)
        before = observe_item(vault_db)
        assert before == [(item, REVISION, organization, collection, None)]

        run('artisan', 'migrate', '--force', '--no-ansi')
        actors = json.loads(run(HERE / 'seed.php', 'seed', organization, collection, item, REVISION, home))
        env['ORBIT_NATS_SEED'] = (home / 'nats.seed').read_text()
        nats_config = home / 'nats.conf'
        nats_config.write_bytes(run(HERE / 'seed.php', 'bus', home / 'nats'))
        launch(stack, directory, 'nats', [artifact / 'nats-server', '-c', nats_config], env, home)
        wait(lambda: request(MONITOR, '/varz')[0] == 200)
        launch(stack, directory, 'consumer', [*php, 'artisan', 'orbit:engine-consume'], env, gateway)
        streams_before = wait(lambda: bus_streams() if 'consuming receipts' in (directory / 'consumer.log').read_text() else None)

        if rust:
            rust_env = {**env, 'SPIKE_GATEWAY_DB': str(db), 'SPIKE_NATIVE_DB': str(home / 'native.sqlite'),
                        'SPIKE_VAULT_SOCKET': env['ORBIT_RUST_SOCKET'], 'SPIKE_TRACE_FAMILY_INGRESS': '1',
                        'TOKIO_WORKER_THREADS': '2'}
            launch(stack, directory, 'rust', trace('rust', rust, 'serve'), rust_env, home)
            wait(lambda: Path(env['ORBIT_RUST_SOCKET']).is_socket())
        launch(stack, directory, 'php', trace('php', *php, '-S', ':'.join(map(str, GATEWAY)), '-t', 'public'), env, gateway)
        wait(lambda: request(GATEWAY, '/up')[0] == 200)

        headers = {'Accept': 'application/json'}
        status, response, _ = request(GATEWAY, '/api/v1/vault', headers=headers)
        start = json.loads(response)['data']
        assert status == 200 and start['configured'] and start['items'] == 1
        assert rows(db, 'select cipher_id,revision_date from vault_items') == [(item, REVISION)]
        assert [row[0] for row in rows(db, "select key from settings where scope_type='gateway' and key in (?,?,?,?) order by key",
                                       *CONFIGURATION_KEYS)] == CONFIGURATION_KEYS
        ids = [str(uuid.uuid4()), str(uuid.uuid4())]
        key = 'retain-published-vault-items'
        headers |= {'Content-Type': 'application/json', 'Idempotency-Key': key}

        replies = []
        for request_id in ids:
            status, response, elapsed = request(GATEWAY, '/api/v1/vault', 'DELETE',
                                                headers | {'X-Orbit-Request-Id': request_id}, BODY)
            reply = json.loads(response)
            assert status == 202, (status, reply)
            assert reply['meta']['request_id'] == request_id
            data = reply['data']
            assert data['status'] == 'succeeded' and data['sequence'] == 2
            assert data['input'] == {'intent': {'keep_items': True}}
            assert data['result'] == {'outcome': 'succeeded', 'data': {'backend': 'absent'}}
            replies.append({'status': status, 'data': data, 'milliseconds': round(elapsed, 2)})
        first, replay = (reply['data'] for reply in replies)
        assert replay == first
        operation = first['id']
        status, response, _ = request(GATEWAY, f'/api/v1/operations/{operation}', headers={'Accept': 'application/json'})
        readback = json.loads(response)['data']
        assert status == 200 and readback['status'] == 'succeeded' and readback['id'] == operation
        status, response, _ = request(GATEWAY, '/api/v1/vault', headers={'Accept': 'application/json'})
        end = json.loads(response)['data']
        assert status == 200 and not end['configured'] and end['items'] == 0 and end['last_error'] is None
        assert rows(db, 'select count(*) from vault_items') == [(0,)]
        persisted = rows(db, "select id,node_id,target_id,lock_key,json_extract(state,'$.swamp_run_id'),idempotency_key,length(idempotency_fingerprint) "
                             "from operations where kind='vault.teardown'")
        assert persisted == [(operation, actors['gateway'], actors['gateway'], None, None, key, 64)]
        remaining = rows(db, "select scope_type,scope_id,key from settings where key like 'vault.%' order by scope_type,key")
        assert remaining == [('gateway', 0, f'vault.operation.{actors["pending_snapshot"]}'),
                             ('node', actors['caller'], 'vault.operation.99999')]
        assert rows(db, 'select count(*) from jobs') == [(0,)]
        audit = rows(db, 'select request_id,command,caller_node_id,target_node_id,status,error_code '
                         'from activity_log where request_id in (?,?) order by id', *ids)
        assert [row[:3] for row in audit] == [(request_id, 'vault:destroy', actors['caller']) for request_id in ids]
        assert all(row[3:] == (None, 'succeeded', None) for row in audit), audit
        delivery = wait(lambda: lines if len(lines := notices.read_text().splitlines()) >= 3 else None)
        expected = [('operation.created', 'orbit', 'queued', 1), ('operation.updated', f'operation.{operation}', 'succeeded', 2),
                    ('operation.updated', 'orbit', 'succeeded', 2)]
        expected_data = {'id': operation, 'kind': 'vault.teardown', 'target_type': 'vault', 'target_id': actors['gateway'], 'current_step': None}
        events = [json.loads(line) for line in delivery]
        assert events == [{'type': event, 'channel': channel, 'data': expected_data | {'status': state, 'sequence': seq}}
                          for event, channel, state, seq in expected], events
        assert rows(db, 'select count(*) from rust_firewall_notices') == [(0,)]
        assert {'ORDERS', 'RECEIPTS', 'ENGINE'} <= streams_before.keys(), streams_before
        assert bus_streams() == streams_before and all(value == 0 for value in streams_before.values())
        after = observe_item(vault_db)
        assert after == before

        php_trace = trace_connections(directory / 'php.trace')
        rust_trace = trace_connections(directory / 'rust.trace') if rust else []
        php_socket_calls = [line for line in php_trace if 'vault.sock' in line]
        network = [line for line in php_trace + rust_trace if 'AF_INET' in line]
        assert not network, network
        assert len(php_socket_calls) == bool(rust), php_socket_calls
        ingress = []
        if rust:
            ingress = [json.loads(line.split('family-ingress ', 1)[1]) for line in (directory / 'rust.log').read_text().splitlines()
                       if 'family-ingress ' in line]
            assert ingress == [['DELETE', '/api/v1/vault', '127.0.0.2', 202]]

        return {'scenario': 'retain-published-vault-items', 'owner': owner, 'actor_nodes': actors,
                'request_ids': ids, 'operation_id': operation, 'replies': replies, 'audit': audit, 'notices': events,
                'before': before, 'after': after, 'local_start': {'configured': start['configured'], 'items': start['items']},
                'local_end': {'configured': end['configured'], 'items': end['items'], 'remaining_settings': remaining},
                'machine_stream_messages': streams_before, 'ingress': ingress, 'network_connects': len(network),
                'vaultwarden_sha256': sha256(artifact / 'vaultwarden'), 'rust_sha256': sha256(rust) if rust else None,
                'php_sha256': sha256(Path(subprocess.check_output(['which', 'php'], env=env, text=True).strip()))}


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, signals_exit)
    owner, directory, gateway, artifact, *rust = sys.argv[1:]
    assert owner in ('php', 'rust') and (owner == 'rust') == bool(rust)
    assert sorted(socket.if_nameindex()) == [(1, 'lo')]
    os.umask(0o077)
    result = leg(owner, Path(directory), Path(gateway), Path(artifact), Path(rust[0]) if rust else None)
    print(json.dumps(result, indent=2, sort_keys=True))
