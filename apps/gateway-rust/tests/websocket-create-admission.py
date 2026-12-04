#!/usr/bin/env python3
"""Exercise the keyless HTTP listener and credential worker with a migrated Gateway store."""
import argparse
import json
import subprocess
import uuid
from pathlib import Path

from credential_gateway import credential_gateway, php


def exchange(socket_path, method, path, body, peer="10.232.0.2", key=None):
    request_id = str(uuid.uuid4())
    command = [
        "curl", "--silent", "--show-error", "--max-time", "12", "--noproxy", "*",
        "--unix-socket", str(socket_path), "--request", method,
        "--header", "Content-Type: application/json",
        "--header", f"X-Orbit-Request-Id: {request_id}",
        "--data-binary", "@-", "--write-out", "\n%{http_code}", f"http://127.0.0.1{path}",
    ]
    if peer:
        command.extend(["--header", f"X-Orbit-Ingress-Peer: {peer}"])
    if key:
        command.extend(["--header", f"Idempotency-Key: {key}"])
    output = subprocess.run(command, input=json.dumps(body), capture_output=True,
                            check=True, text=True, timeout=14).stdout
    content, status = output.rsplit("\n", 1)
    try:
        reply = json.loads(content)
    except ValueError:
        raise AssertionError(f"Non-JSON reply from {path}: HTTP {status}") from None
    return int(status), reply, request_id


def verify(binary, nats):
    with credential_gateway(binary, nats) as (db, keyed, listener_socket, worker):
        db.executescript("""
            insert into nodes (id,name,public_ssh_host,wireguard_ip,status) values
              (1,'gateway','10.232.0.1','10.232.0.1','active'),
              (2,'peer','10.232.0.2','10.232.0.2','active'),
              (3,'denied','10.232.0.3','10.232.0.3','active'),
              (4,'inactive','10.232.0.4','10.232.0.4','provisioning'),
              (5,'other-peer','10.232.0.5','10.232.0.5','active');
            insert into node_roles (node_id,role,status) values (1,'gateway','active');
            insert into node_access (consumer_node_id,serving_node_id) values (2,1), (5,1);
        """)

        def create(body, **options):
            status, reply, request_id = exchange(listener_socket, "POST", "/api/v1/websocket-apps",
                                                  body, **options)
            assert db.execute("select count(*) from activity_log where request_id=?", (request_id,)).fetchone() == (1,)
            return status, reply

        for peer, code in [("10.232.0.9", "peer.identity_unknown"), ("10.232.0.4", "peer.identity_unknown"),
                           ("10.232.0.3", "node_access.required")]:
            status, rejected = create({"name": "target"}, peer=peer)
            assert (status, rejected["error"]["code"]) == (403, code)
        status, rejected = create({"name": "gateway"})
        assert (status, rejected["error"]["code"]) == (422, "validation.failed")
        status, initial = create({"name": "target"}, key="create")
        assert status == 202, (status, initial.get("error", {}).get("code"))
        operation = initial["data"]["id"]
        assert create({"name": "target"}, key="create")[1]["data"]["id"] == operation

        def php_read():
            return php(r'''
require "vendor/autoload.php";
$app = require "bootstrap/app.php";
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
$secret = App\Models\WebSocketApp::query()->where("name", "target")->sole()->secret;
exit(strlen($secret) === 40 && ctype_alnum($secret) ? 0 : 1);
''', keyed)

        php_read()
        original_ciphertext = db.execute("select secret from websocket_apps where name='target'").fetchone()[0]
        def rotate(name="target", body=None, **options):
            status, reply, request_id = exchange(
                listener_socket, "POST", f"/api/v1/websocket-apps/{name}/rotate", body, **options,
            )
            assert db.execute("select count(*) from activity_log where request_id=?", (request_id,)).fetchone() == (1,)
            return status, reply

        for peer, code in [("10.232.0.9", "peer.identity_unknown"), ("10.232.0.4", "peer.identity_unknown"),
                           ("10.232.0.3", "node_access.required")]:
            status, rejected = rotate(peer=peer)
            assert (status, rejected["error"]["code"]) == (403, code)
        status, rejected = rotate(key="invalid!")
        assert (status, rejected["error"]["code"]) == (422, "validation.failed")
        status, rotated = rotate(key="rotate")
        assert status == 202, (status, rotated.get("error", {}).get("code"))
        php_read()
        rotated_ciphertext, generation = db.execute(
            "select secret, credential_generation from websocket_apps where name='target'"
        ).fetchone()
        assert rotated_ciphertext != original_ciphertext and generation == 2
        for data in [initial, rotated]:
            assert original_ciphertext not in json.dumps(data) and rotated_ciphertext not in json.dumps(data)
        status, replayed = rotate(key="rotate")
        assert status == 202 and replayed["data"]["id"] == rotated["data"]["id"]
        assert db.execute("select credential_generation from websocket_apps where name='target'").fetchone() == (2,)
        worker.terminate()
        worker.wait(timeout=10)
        assert create({"name": "target"}, key="create")[1]["data"]["id"] == operation
        status, replayed = rotate(key="rotate")
        assert status == 202, (status, replayed.get("error", {}).get("code"))
        assert replayed["data"]["id"] == rotated["data"]["id"]
        status, rejected = rotate(key="rotate", peer="10.232.0.3")
        assert (status, rejected["error"]["code"]) == (403, "node_access.required")
        status, rejected = rotate(key="rotate", peer="10.232.0.9")
        assert (status, rejected["error"]["code"]) == (403, "peer.identity_unknown")
        status, rejected = rotate(name="invalid_slug", key="rotate")
        assert (status, rejected["error"]["code"]) == (404, "http.404")
        for options in [{"name": "other-app"}, {"body": {"changed": True}}, {"peer": "10.232.0.5"}]:
            status, rejected = rotate(key="rotate", **options)
            assert (status, rejected["error"]["code"]) == (409, "operation.idempotency_conflict")
        assert db.execute(
            "select secret, credential_generation from websocket_apps where name='target'"
        ).fetchone() == (rotated_ciphertext, generation)

        status, unavailable = create({"name": "unavailable"}, key="unavailable")
        assert (status, unavailable["error"]["code"]) == (503, "websocket.gateway_unavailable")
        status, unavailable = rotate(key="worker-down")
        assert (status, unavailable["error"]["code"]) == (503, "websocket.gateway_unavailable")
        assert db.execute("select count(*) from operations").fetchone() == (2,)

        def destroy():
            return exchange(listener_socket, "DELETE", "/api/v1/websocket-apps/target", None, key="destroy")

        status, removed, _ = destroy()
        assert status == 202 and removed["data"]["kind"] == "websocket.app_destroy"
        assert destroy()[1]["data"]["id"] == removed["data"]["id"]
        assert db.execute("select count(*) from websocket_apps where name='target'").fetchone() == (0,)
        assert db.execute("select count(*) from operations").fetchone() == (3,)
    print("WebSocket create and public rotate committed; PHP decrypted both; peer, replay, Activity and worker outage checks passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--nats", default="/usr/sbin/nats-server")
    args = parser.parse_args()
    verify(args.binary.resolve(strict=True), args.nats)
