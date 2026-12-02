#!/usr/bin/env python3
"""Check Rotate replacement handling, attachment drift, refusal order and rollback on the compiled handler."""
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

KIND = 'websocket.app_rotate'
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


def seed_app(db, name):
    return db.execute(
        'insert into websocket_apps(name,app_id,key,secret) values(?,?,?,?) returning id',
        (name, uuid.uuid4().hex, uuid.uuid4().hex, 'opaque-fixture-original'),
    ).fetchone()[0]


def curl(socket, name, key, fingerprint=FINGERPRINT, *, prepared=None, deprecated=False):
    return subprocess.Popen([
        'curl', '--silent', '--show-error', '--max-time', '10', '--noproxy', '*',
        '--unix-socket', str(socket), '--request', 'POST',
        '--header', 'Content-Type: application/json',
        '--header', 'X-Orbit-Ingress-Peer: 10.232.0.2',
        '--header', f'X-Orbit-Request-Id: {uuid.uuid4()}',
        '--header', f'Idempotency-Key: {key}',
        '--header', f'X-Orbit-Ingress-Fingerprint: {fingerprint}',
        '--data-binary', '@-', '--write-out', '\n%{http_code}', f'http://127.0.0.1/api/v1/websocket-apps/{name}/rotate',
    ], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True), json.dumps({
        'actor_node_id': 2, 'registry_key': key, 'operation_version': 1,
        'version_deprecated': deprecated, 'secret_ciphertext': prepared,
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
        insert into projects (id,name,slug,repository_url,repository_identity,code)
          values (1,'Fixture','fixture','https://fixture.invalid/repo','fixture/repo','FIX');
        insert into instances (id,project_id,node_id,name,checkout_path)
          values (1,1,2,'fixture','/fixture');
    """)
    app_id = seed_app(db, 'target')
    attach = seed_app(db, 'attach')
    seed_app(db, 'gateway')
    db.commit()

    assert scalar(db, 'select count(*) from websocket_app_targets where websocket_app_id=?', (attach,)) == 0
    db.execute('begin immediate')
    db.execute('insert into websocket_app_targets(websocket_app_id,instance_id) values (?,1)', (attach,))
    pending, body = curl(socket, 'attach', 'after-empty')
    pending.stdin.write(body)
    pending.stdin.close()
    pending.stdin = None
    time.sleep(0.25)
    assert pending.poll() is None, 'Admission completed ahead of the SQLite writer'
    db.commit()
    unchanged = ledger(db)
    refuse(response((pending, None)), 'websocket.attachments_changed')
    assert ledger(db) == unchanged and log.read_text().count('websocket-rotate-sql target') == 1
    refuse(request(socket, 'absent', 'absent'), 'http.404', status=404)
    refuse(request(socket, 'gateway', 'reserved'), 'websocket.app_reserved')
    proofs.append('an attachment committed after the empty sample refused under the writer before preparation, with missing and reserved outcomes retained')

    app_public = db.execute('select id,name,app_id,key from websocket_apps where id=?', (app_id,)).fetchone()
    ciphertext = uuid.uuid4().hex
    status, original = request(socket, 'target', 'original', prepared=ciphertext)
    assert status == 202
    original = original['data']
    original_id = original['id']
    original_input = original['input']
    assert original_input['app'] == dict(zip(('id', 'name', 'app_id', 'key'), app_public)) | {
        'instance_ids': [], 'instance_rollout': {
            'state': 'configuration_stored', 'instance_ids': [], 'requires_env_sync': True, 'requires_reload': True,
        },
    }
    assert ciphertext not in json.dumps(original)
    assert db.execute('select credential_generation,secret from websocket_apps where id=?', (app_id,)).fetchone() == (2, ciphertext)
    assert scalar(db, 'select credential_generation from websocket_registry_operations') == 2
    assert ledger(db)[:4] == (unchanged[0] + 1, 1, 1, 1)
    proofs.append('one opaque replacement preserved app identity, advanced generation and revision once, and committed both receipts and one redacted notice')

    committed = ledger(db)
    refuse(request(socket, 'other-name', 'original'), 'websocket.idempotency_conflict')
    refuse(request(socket, 'target', 'original', OTHER_FINGERPRINT), 'operation.idempotency_conflict')
    assert request(socket, 'target', 'original', deprecated=True)[1]['data']['input'] == original_input
    assert ledger(db) == committed

    db.execute('insert into operation_idempotency_aliases values (?,?,?,?)', (KIND, 'alias', FINGERPRINT, original_id))
    db.execute('update websocket_apps set credential_generation = 3 where id=?', (app_id,))
    db.commit()
    before = ledger(db)
    status, replayed = request(socket, 'target', 'alias', prepared=uuid.uuid4().hex, deprecated=True)
    assert status == 202 and replayed['data']['input'] == original_input
    assert db.execute('select credential_generation,secret from websocket_apps where id=?', (app_id,)).fetchone() == (3, ciphertext)
    assert ledger(db) == before
    proofs.append('both replay layers retain the saved generation and rollout after a later generation, and alias replay rolls back speculative replacement')

    db.execute("update node_roles set status='provisioning' where role='gateway'")
    db.commit()
    refuse(request(socket, 'target', 'no-material'), 'gateway.unhandled', status=500)
    refuse(request(socket, 'target', 'alias', prepared=uuid.uuid4().hex, deprecated=True), 'websocket.gateway_missing')
    assert ledger(db) == before
    db.execute("update node_roles set status='active' where role='gateway'")
    db.execute('insert into deprecated_operation_versions (kind,version) values (?,1)', (KIND,))
    db.commit()
    refuse(request(socket, 'target', 'fence', prepared=uuid.uuid4().hex), 'operation.version_deprecated')
    assert db.execute('select credential_generation,secret from websocket_apps where id=?', (app_id,)).fetchone() == (3, ciphertext)
    assert ledger(db) == before
    proofs.append('missing material precedes active Gateway and late replay, and the SQLite version fence rolls back the replacement')

    marker = uuid.uuid4().hex
    refuse(request(socket, 'target', 'invalid', prepared=[marker]), 'gateway.unhandled', status=400)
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
            'SPIKE_WEBSOCKET_ROTATE': '1', 'SPIKE_TRACE_WEBSOCKET_ROTATE_SQL': '1', 'TOKIO_WORKER_THREADS': '2',
        }
        for key in ('APP_KEY', 'APP_PREVIOUS_KEYS'):
            blocked = subprocess.run([binary, 'serve'], env=listener_env | {key: 'unused-fixture'},
                                     capture_output=True, timeout=5)
            assert blocked.returncode != 0 and not socket.is_socket(), 'Rotate started with Gateway key variables present'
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
