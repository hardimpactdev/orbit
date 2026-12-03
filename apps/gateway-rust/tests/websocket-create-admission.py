#!/usr/bin/env python3
"""Exercise the keyless HTTP listener and credential worker with a migrated Gateway store."""
import argparse
import base64
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
import time
import uuid

GATEWAY = Path(__file__).resolve().parents[2] / "gateway"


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


def php(source, env, content=None):
    return subprocess.run(
        ["php", "-r", source], input=content, capture_output=True, check=True,
        text=True, cwd=GATEWAY, env=env, timeout=15,
    ).stdout


def wait_ready(process, ready):
    for _ in range(100):
        assert process.poll() is None, "Fixture service exited before readiness"
        if ready():
            return
        time.sleep(0.05)
    raise RuntimeError("Fixture service did not become ready")


def launch(stack, argv, logfile, env=None):
    log = stack.enter_context(logfile.open("wb"))
    process = subprocess.Popen(argv, env=env, stdout=log, stderr=log)

    def stop():
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=10)

    stack.callback(stop)
    return process


def verify(binary, nats):
    with tempfile.TemporaryDirectory(prefix="ws-credential-") as directory, ExitStack() as stack:
        root = Path(directory)
        database = root / "gateway.sqlite"
        database.touch()
        storage = root / "storage"
        (storage / "logs").mkdir(parents=True)
        worker_socket, listener_socket = root / "worker.sock", root / "http.sock"
        common = {
            "PATH": os.environ["PATH"], "HOME": str(root), "ORBIT_HOME": str(root),
            "APP_ENV": "testing", "CACHE_STORE": "array", "TOKIO_WORKER_THREADS": "2",
            "DB_CONNECTION": "sqlite", "DB_DATABASE": str(database),
            "LARAVEL_STORAGE_PATH": str(storage),
            "APP_CONFIG_CACHE": str(root / "config.php"),
            "APP_PACKAGES_CACHE": str(root / "packages.php"),
            "APP_SERVICES_CACHE": str(root / "services.php"),
            "ORBIT_RUST_ENGINE_SOCKET": str(worker_socket),
            "SPIKE_NATIVE_DB": str(root / "native.sqlite"),
        }
        keyed = common | {"APP_KEY": "base64:" + base64.b64encode(os.urandom(32)).decode()}
        subprocess.run(["php", "artisan", "migrate", "--force", "--no-interaction"],
                       cwd=GATEWAY, env=keyed, capture_output=True, check=True, timeout=30)
        db = stack.enter_context(sqlite3.connect(database, timeout=5))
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

        seed_file = root / "nats.seed"
        seed = php(
            r'require "vendor/autoload.php"; echo App\Infrastructure\Engine\NatsCredentials::userSeed(App\Infrastructure\Engine\NatsCredentials::newSeed(), "worker");',
            keyed,
        )
        seed_file.write_text(seed)
        seed_file.chmod(0o600)
        public_key = php(
            r'require "vendor/autoload.php"; echo App\Infrastructure\Engine\NatsCredentials::publicKey(stream_get_contents(STDIN));',
            keyed, seed,
        )
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        config = root / "nats.conf"
        config.write_text(f"listen: 127.0.0.1:{port}\nauthorization {{ users: [{{ nkey: {public_key} }}] }}\n")
        broker = launch(stack, [nats, "-c", config], root / "nats.log")

        def nats_ready():
            with socket.socket() as client:
                return client.connect_ex(("127.0.0.1", port)) == 0

        wait_ready(broker, nats_ready)
        worker = launch(stack, [binary, "engine:worker"], root / "worker.log", keyed | {
            "SPIKE_NATS_URL": f"nats://127.0.0.1:{port}", "SPIKE_NATS_SEED_FILE": str(seed_file),
        })
        wait_ready(worker, worker_socket.is_socket)
        listener_env = common | {"ORBIT_RUST_LISTEN_SOCKET": str(listener_socket)}
        blocked = subprocess.run([binary, "serve"], env=listener_env | {"APP_KEY": keyed["APP_KEY"]},
                                 capture_output=True, timeout=5)
        assert blocked.returncode != 0 and not listener_socket.exists()
        listener = launch(stack, [binary, "serve"], root / "listener.log", listener_env)
        wait_ready(listener, listener_socket.is_socket)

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
