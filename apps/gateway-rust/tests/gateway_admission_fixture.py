#!/usr/bin/env python3
"""Private credential worker and public listener on an isolated, PHP-migrated store."""
import base64
from contextlib import ExitStack, contextmanager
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
    output = subprocess.run(command, input="" if body is None else json.dumps(body), capture_output=True,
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


@contextmanager
def gateway_fixture(binary, nats, worker_env=None, shared_env=None):
    with tempfile.TemporaryDirectory(prefix="gateway-admission-") as directory, ExitStack() as stack:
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
        common.update(shared_env or {})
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
        worker = launch(stack, [binary, "engine:worker"], root / "worker.log", keyed | (worker_env or {}) | {
            "SPIKE_NATS_URL": f"nats://127.0.0.1:{port}", "SPIKE_NATS_SEED_FILE": str(seed_file),
        })
        wait_ready(worker, worker_socket.is_socket)
        listener_env = common | {"ORBIT_RUST_LISTEN_SOCKET": str(listener_socket)}
        blocked = subprocess.run([binary, "serve"], env=listener_env | {"APP_KEY": keyed["APP_KEY"]},
                                 capture_output=True, timeout=5)
        assert blocked.returncode != 0 and not listener_socket.exists()
        listener = launch(stack, [binary, "serve"], root / "listener.log", listener_env)
        wait_ready(listener, listener_socket.is_socket)

        yield db, root, worker, keyed
