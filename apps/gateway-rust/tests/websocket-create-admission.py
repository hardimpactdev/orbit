#!/usr/bin/env python3
"""Check Create material handling, refusal order and rollback on the compiled private handler."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import uuid

KIND = 'websocket.app_create'
FINGERPRINT = 'a' * 64
OTHER_FINGERPRINT = 'b' * 64
ROOT = Path(__file__).resolve().parents[3]


def scalar(db, sql, bindings=()):
    return db.execute(sql, bindings).fetchone()[0]


def ledger(db):
    return (
        scalar(db, 'select revision from websocket_registry where id=1'),
        scalar(db, 'select count(*) from websocket_registry_operations'),
        scalar(db, 'select count(*) from operations'),
        scalar(db, 'select count(*) from rust_firewall_notices'),
        db.execute('select id,name,app_id from websocket_apps order by id').fetchall(),
    )


def material():
    return {'app_id': uuid.uuid4().hex[:20], 'key': uuid.uuid4().hex[:20], 'secret_ciphertext': uuid.uuid4().hex}


def curl(socket, name, key, fingerprint=FINGERPRINT, *, prepared=None, deprecated=False):
    return subprocess.Popen([
        'curl', '--silent', '--show-error', '--max-time', '10', '--noproxy', '*',
        '--unix-socket', str(socket), '--request', 'POST',
        '--header', 'Content-Type: application/json',
        '--header', 'X-Orbit-Ingress-Peer: 10.232.0.2',
        '--header', f'X-Orbit-Request-Id: {uuid.uuid4()}',
        '--header', f'Idempotency-Key: {key}',
        '--header', f'X-Orbit-Ingress-Fingerprint: {fingerprint}',
        '--data-binary', '@-', '--write-out', '\n%{http_code}', 'http://127.0.0.1/api/v1/websocket-apps',
    ], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True), json.dumps({
        'actor_node_id': 2, 'registry_key': key, 'operation_version': 1,
        'version_deprecated': deprecated, 'name': name, 'prepared_app': prepared,
    })


def response(exchange):
    process, body = exchange
    out, _ = process.communicate(body, timeout=12)
    assert process.returncode == 0, 'Private request failed to reach the isolated socket'
    body, status = out.rsplit('\n', 1)
    return int(status), json.loads(body)


def request(socket, name, key, fingerprint=FINGERPRINT, **options):
    return response(curl(socket, name, key, fingerprint, **options))


def refuse(reply, code, status=409):
    assert reply == (status, {'error': {'code': code}}), (reply[0], reply[1].get('error'))


def run(db, socket, log):
    proofs = []
    db.executescript("""
        insert into nodes (id,name,public_ssh_host,wireguard_ip,status) values
          (1,'gateway','10.232.0.1','10.232.0.1','active'),(2,'peer','10.232.0.2','10.232.0.2','active');
        insert into node_roles (node_id,role,status) values (1,'gateway','active');
    """)
    new = material()
    ciphertext = new['secret_ciphertext']
    before = ledger(db)
    status, original = request(socket, 'target', 'original', prepared=new)
    assert status == 202
    original = original['data']
    original_id = original['id']
    original_input = original['input']
    app_id = original_input['app']['id']
    assert original_input['app'] == {
        'id': app_id, 'name': 'target', 'app_id': new['app_id'], 'key': new['key'], 'instance_ids': [],
    }
    assert ciphertext not in json.dumps(original)
    assert scalar(db, 'select secret from websocket_apps where id=?', (app_id,)) == ciphertext
    assert ledger(db)[:4] == (before[0]+1, 1, 1, 1)
    proofs.append('Create committed one app, revision, receipt pair and redacted notice with the exact opaque binding')

    committed = ledger(db)
    refuse(request(socket, 'target', 'duplicate'), 'validation.failed', status=422)
    refuse(request(socket, 'other-name', 'original'), 'websocket.idempotency_conflict')
    refuse(request(socket, 'target', 'original', OTHER_FINGERPRINT), 'operation.idempotency_conflict')
    assert request(socket, 'target', 'original', deprecated=True)[1]['data']['input'] == original_input
    assert ledger(db) == committed
    proofs.append('actor-key, name and fingerprint fences preserved precedence with missing material')

    db.execute('insert into operation_idempotency_aliases values (?,?,?,?)', (KIND, 'alias', FINGERPRINT, original_id))
    db.execute('delete from websocket_apps where id=?', (app_id,))
    db.commit()
    before = ledger(db)
    status, replayed = request(socket, 'target', 'alias', prepared=material(), deprecated=True)
    assert status == 202 and replayed['data']['input'] == original_input
    assert ledger(db) == before
    proofs.append('late alias replay rolls back the speculative issue and retains the original registry receipt')

    db.execute("update node_roles set status='provisioning' where role='gateway'")
    db.commit()
    refuse(request(socket, 'target', 'no-material'), 'gateway.unhandled', status=500)
    refuse(request(socket, 'target', 'alias', prepared=material(), deprecated=True), 'websocket.gateway_missing')
    assert ledger(db) == before
    db.execute("update node_roles set status='active' where role='gateway'")
    db.execute('insert into deprecated_operation_versions (kind,version) values (?,1)', (KIND,))
    db.commit()
    refuse(request(socket, 'fenced', 'fence', prepared=material()), 'operation.version_deprecated')
    assert ledger(db) == before
    proofs.append('issuance and Gateway failures preserve stock order, and the SQLite version fence rolls back the issue')

    db.execute("""
        with recursive nums(n) as (select 1 union all select n+1 from nums where n < 10000)
        insert into websocket_apps(name,app_id,key,secret)
        select 'existing-'||n,'id-'||n,'key-'||n,'opaque' from nums
    """)
    db.commit()
    full = ledger(db)
    refuse(request(socket, 'gateway', 'reserved'), 'validation.failed', status=422)
    refuse(request(socket, 'existing-1', 'occupied'), 'validation.failed', status=422)
    refuse(request(socket, 'fresh', 'capacity', prepared=material()), 'websocket.app_limit')
    assert ledger(db) == full
    proofs.append('reserved and occupied names are checked before the writer reaches the 10,000-app limit')

    malformed = material()
    marker = malformed['secret_ciphertext']
    malformed['app_id'] = [marker]
    refuse(request(socket, 'invalid', 'invalid', prepared=malformed), 'gateway.unhandled', status=400)
    assert ciphertext not in log.read_text() and marker not in log.read_text()
    assert ciphertext not in scalar(db, 'select notice from rust_firewall_notices')
    proofs.append('malformed transport and failed transactions left ciphertext out of responses, diagnostics and the notice')
    return proofs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('scratch', type=Path)
    args = parser.parse_args()
    binary, scratch = args.binary.resolve(strict=True), args.scratch.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='admission-', dir=scratch) as name:
        work = Path(name)
        database, socket, log = work/'gateway.sqlite', work/'s', work/'rust.log'
        database.touch()
        storage = work/'storage'
        (storage/'logs').mkdir(parents=True)
        env = os.environ | {
            'APP_ENV': 'testing', 'APP_KEY': 'base64:'+base64.b64encode(os.urandom(32)).decode(),
            'APP_CONFIG_CACHE': str(work/'config.php'), 'APP_PACKAGES_CACHE': str(work/'packages.php'),
            'APP_SERVICES_CACHE': str(work/'services.php'), 'ORBIT_HOME': str(work),
            'LARAVEL_STORAGE_PATH': str(storage), 'CACHE_STORE': 'array', 'DB_CONNECTION': 'sqlite',
            'DB_DATABASE': str(database), 'SPIKE_NATIVE_DB': str(work/'native.sqlite'),
            'SPIKE_WEBSOCKET_SYNC_SOCKET': str(socket), 'ORBIT_RUST_ENGINE_SOCKET': str(work/'relay'),
            'SPIKE_TRACE_WEBSOCKET_ATTACHMENTS': '1', 'TOKIO_WORKER_THREADS': '2', 'TMPDIR': str(work),
        }
        subprocess.run(['php', 'artisan', 'migrate', '--force', '--no-interaction'], cwd=ROOT/'apps/gateway',
                       env=env, stdout=subprocess.DEVNULL, check=True, timeout=30)
        listener_env = {
            'PATH': os.environ['PATH'], 'HOME': str(work), 'TMPDIR': str(work), 'XDG_CACHE_HOME': str(work/'xdg'),
            'DB_DATABASE': str(database), 'SPIKE_NATIVE_DB': str(work/'native.sqlite'),
            'SPIKE_WEBSOCKET_SYNC_SOCKET': str(socket), 'ORBIT_RUST_ENGINE_SOCKET': str(work/'relay'),
            'SPIKE_WEBSOCKET_CREATE': '1', 'TOKIO_WORKER_THREADS': '2',
        }
        for key in ('APP_KEY', 'APP_PREVIOUS_KEYS'):
            blocked = subprocess.run([binary, 'serve'], env=listener_env | {key: 'unused-fixture'},
                                     capture_output=True, timeout=5)
            assert blocked.returncode != 0 and not socket.is_socket(), 'Create started with Gateway key variables present'
        with log.open('wb') as logfile, sqlite3.connect(database, timeout=5) as db:
            db.execute('pragma foreign_keys=on')
            service = subprocess.Popen([binary, 'serve'], env=listener_env, stdout=logfile, stderr=logfile, cwd=work)
            try:
                for _ in range(100):
                    if socket.is_socket():
                        break
                    assert service.poll() is None, 'Compiled private listener exited during setup'
                    time.sleep(0.05)
                assert socket.is_socket(), 'Compiled private listener did not become ready'
                checks = run(db, socket, log)
            finally:
                service.terminate()
                service.wait(timeout=10)
        print(json.dumps({'binary_sha256': hashlib.file_digest(binary.open('rb'), 'sha256').hexdigest(),
                          'checks': checks, 'key_environment_guard_verified': True, 'disposable_database_removed': True}))


if __name__ == '__main__':
    main()
