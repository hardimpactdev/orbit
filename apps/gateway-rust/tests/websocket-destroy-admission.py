#!/usr/bin/env python3
"""Check Destroy refusal order, late replay and rollback on the compiled private handler."""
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

KIND = 'websocket.app_destroy'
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


def app(db, name):
    return db.execute(
        'insert into websocket_apps(name,app_id,key,secret) values(?,?,?,?) returning id',
        (name, uuid.uuid4().hex, uuid.uuid4().hex, 'opaque-fixture-ciphertext'),
    ).fetchone()[0]


def curl(socket, name, key, fingerprint=FINGERPRINT, *, deprecated=False):
    return subprocess.Popen([
        'curl', '--silent', '--show-error', '--max-time', '10', '--noproxy', '*',
        '--unix-socket', str(socket), '--request', 'DELETE',
        '--header', 'Content-Type: application/json',
        '--header', 'X-Orbit-Ingress-Peer: 10.232.0.2',
        '--header', f'X-Orbit-Request-Id: {uuid.uuid4()}',
        '--header', f'Idempotency-Key: {key}',
        '--header', f'X-Orbit-Ingress-Fingerprint: {fingerprint}',
        '--data-binary', json.dumps({
            'actor_node_id': 2, 'registry_key': key, 'operation_version': 1,
            'version_deprecated': deprecated,
        }),
        '--write-out', '\n%{http_code}', f'http://127.0.0.1/api/v1/websocket-apps/{name}',
    ], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


def response(process):
    out, _ = process.communicate(timeout=12)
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
        insert into projects (id,name,slug,repository_url,repository_identity,code)
          values (1,'Fixture','fixture','https://fixture.invalid/repo','fixture/repo','FIX');
        insert into instances (id,project_id,node_id,name,checkout_path)
          values (1,1,2,'fixture','/fixture');
    """)
    app(db, 'gateway')
    target = app(db, 'target')
    app(db, 'attached')
    attach = scalar(db, "select id from websocket_apps where name='attached'")
    db.commit()

    assert scalar(db, 'select count(*) from websocket_app_targets where websocket_app_id=?', (attach,)) == 0
    db.execute('begin immediate')
    db.execute('insert into websocket_app_targets(websocket_app_id,instance_id) values (?,1)', (attach,))
    pending = curl(socket, 'attached', 'wait-for-attachment')
    time.sleep(0.25)
    assert pending.poll() is None, 'Admission completed ahead of the SQLite writer'
    db.commit()
    unchanged = ledger(db)
    refuse(response(pending), 'websocket.app_in_use')
    assert ledger(db) == unchanged and log.read_text().count('websocket-attachment-select') == 1
    proofs.append('attachment committed by the preceding writer refused with one attachment SELECT and no mutation')

    refuse(request(socket, 'gateway', 'reserved'), 'websocket.app_reserved')
    refuse(request(socket, 'target', 'policy-closed', deprecated=True), 'operation.version_deprecated')
    assert ledger(db) == unchanged
    proofs.append('reserved and deprecated policy refusals precede every mutation')

    status, original = request(socket, 'target', 'original')
    assert status == 202
    original = original['data']
    original_id = original['id']
    original_input = original['input']
    assert original_input['app']['id'] == target and 'secret' not in original_input['app']
    committed = ledger(db)
    assert committed[:4] == (unchanged[0] + 1, 1, 1, 1)
    assert request(socket, 'target', 'original')[1]['data']['input'] == original_input
    refuse(request(socket, 'target', 'original', OTHER_FINGERPRINT), 'operation.idempotency_conflict')
    refuse(request(socket, 'wrong-name', 'original'), 'websocket.idempotency_conflict')
    assert ledger(db) == committed
    proofs.append('late replay of the matching registry receipt works after delete, with name and fingerprint conflicts ordered')

    db.executemany('insert into operation_idempotency_aliases values (?,?,?,?)', [
        (KIND, 'matching-alias', FINGERPRINT, original_id),
        (KIND, 'conflicting-alias', OTHER_FINGERPRINT, original_id),
    ])
    db.commit()
    refuse(request(socket, 'target', 'conflicting-alias'), 'http.404', status=404)
    new_target = app(db, 'target')
    db.execute('update websocket_registry set revision=revision+1 where id=1')
    db.execute("update node_roles set status='provisioning' where role='gateway'")
    db.commit()
    refuse(request(socket, 'target', 'matching-alias'), 'websocket.gateway_missing')
    db.execute("update node_roles set status='active' where role='gateway'")
    db.commit()
    before = ledger(db)
    status, replayed = request(socket, 'target', 'matching-alias', deprecated=True)
    assert status == 202 and replayed['data']['id'] == original_id
    assert replayed['data']['input'] == original_input and original_input['app']['id'] != new_target
    assert ledger(db) == before
    proofs.append('late aliases follow missing app and Gateway guards, and replay the old identity before version refusal')

    db.execute('insert into deprecated_operation_versions (kind,version) values (?,1)', (KIND,))
    db.commit()
    refuse(request(socket, 'target', 'sqlite-fence'), 'operation.version_deprecated')
    assert ledger(db) == before
    assert scalar(db, 'select count(*) from websocket_app_targets') == 1
    proofs.append('SQLite version trigger rolls back the app delete, revision, receipt and notice')

    old_result = scalar(db, 'select result from websocket_registry_operations where id=?', (original_input['registry_operation_id'],))
    malformed = json.loads(old_result) | {'secret': 'fixture-only'}
    db.execute('update websocket_registry_operations set result=? where id=?', (json.dumps(malformed), original_input['registry_operation_id']))
    db.commit()
    refuse(request(socket, 'target', 'original'), 'gateway.unhandled', status=500)
    assert ledger(db) == before
    db.execute('update websocket_registry_operations set result=? where id=?', (old_result, original_input['registry_operation_id']))
    db.execute('delete from deprecated_operation_versions where kind=?', (KIND,))
    db.execute('delete from operations where id=?', (original_id,))
    db.commit()
    missing_operation = ledger(db)
    status, recovered = request(socket, 'target', 'original')
    assert status == 202 and recovered['data']['input'] == original_input
    recovered_ledger = ledger(db)
    assert recovered_ledger == (
        missing_operation[0], missing_operation[1], missing_operation[2] + 1,
        missing_operation[3] + 1, missing_operation[4],
    )
    proofs.append('inconsistent correlation fails internally, and a matching UUID receipt recovers only the missing Operation')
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
        with log.open('wb') as logfile, sqlite3.connect(database, timeout=5) as db:
            db.execute('pragma foreign_keys=on')
            service = subprocess.Popen([binary, 'serve'], env=env, stdout=logfile, stderr=logfile, cwd=work)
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
                          'checks': checks, 'disposable_database_removed': True}))


if __name__ == '__main__':
    main()
