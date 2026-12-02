"""One real CLI and Gateway queue admission inside the fixture's private network."""
import base64
import collections
import contextlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

BUNDLE = Path(__file__).resolve().parent
HEAD = "808203f471ce523538cec4fb9152077584bd4225"
HTTPS = "https://127.0.0.1:18443"
TASK_QUEUE = "orbit-gateway:queues:tasks"


def require(condition, label):
    if not condition:
        raise RuntimeError(label)


def until(test, label, timeout=20):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := test():
            return result
        time.sleep(0.05)
    raise RuntimeError(label)


def contents(path):
    return path.read_text().splitlines() if path.exists() else []


def operation_state(encoded):
    state = json.loads(encoded)
    if state == []:
        return {}
    require(isinstance(state, dict), "Operation state is an object or an empty list")
    return state


@contextlib.contextmanager
def trap(address, port, connections):
    with socket.socket() as listener:
        listener.bind((address, port))
        listener.listen()
        listener.settimeout(0.1)
        ended = threading.Event()

        def watch():
            while not ended.is_set():
                try:
                    peer, _ = listener.accept()
                except TimeoutError:
                    continue
                connections.append((address, port))
                peer.close()

        thread = threading.Thread(target=watch)
        thread.start()
        try:
            yield
        finally:
            ended.set()
            thread.join()


def exercise(owner, runtime, processes):
    release = BUNDLE / owner
    php = release / "apps/gateway"
    cert = runtime / "tls.pem"
    key = runtime / "tls.key"
    db = runtime / "gateway.sqlite"
    db.touch()
    audit = runtime / "audit"
    env = {
        "PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "HOME": str(runtime), "ORBIT_HOME": str(runtime),
        "APP_ENV": "testing", "APP_DEBUG": "false", "APP_URL": HTTPS,
        "APP_KEY": "base64:" + base64.b64encode(os.urandom(32)).decode(),
        "DB_DATABASE": str(db), "CACHE_STORE": "array", "SESSION_DRIVER": "array",
        "ORBIT_GATEWAY_QUEUE_CONNECTION": "fixture-queue",
        "ORBIT_SWAMP_ADDRESS": "127.0.0.2", "ORBIT_SWAMP_READ_TOKEN": "fixture-read",
        "ORBIT_SWAMP_RUN_TOKEN": "fixture-run", "ORBIT_SWAMP_CA_PATH": str(cert),
        "ORBIT_NATS_PORT": "14222", "ORBIT_PROOF_RUN_EXECUTION": "false",
        "FIXTURE_AUDIT": str(audit), "ORBIT_PROOF_EQUAL_BASE_EVALUATOR": "",
    }
    if owner == "rust":
        evaluator = runtime / "evaluator"
        evaluator.write_text((BUNDLE / "evaluator").read_text())
        evaluator.chmod(0o700)
        env["ORBIT_PROOF_EQUAL_BASE_EVALUATOR"] = str(evaluator)

    def launch(name, args, cwd=php):
        with (runtime / f"{name}.out").open("w") as out, (runtime / f"{name}.err").open("w") as err:
            process = subprocess.Popen(args, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        processes.append(process)
        return process

    def wait(process, label, seconds=30):
        require(process.wait(timeout=seconds) == 0, label)

    def output(args, timeout=6):
        return subprocess.run(args, cwd=php, env=env, capture_output=True, text=True, timeout=timeout)

    def curl(route, *args):
        return output(["curl", "--silent", "--show-error", "--max-time", "3", "--cacert", str(cert), *args, HTTPS + route])

    def queued(key_name=TASK_QUEUE):
        call = output(["valkey-cli", "-h", "127.0.0.1", "-p", "16384", "-n", "1", "LLEN", key_name])
        return int(call.stdout) if call.returncode == 0 and call.stdout.strip().isdigit() else -1

    def row(statement):
        with contextlib.closing(sqlite3.connect(db)) as sql:
            return sql.execute(statement).fetchone()

    wait(launch("tls-key", ["openssl", "req", "-x509", "-nodes", "-newkey", "rsa:2048", "-days", "1",
                           "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
                           "-keyout", str(key), "-out", str(cert)]), "TLS fixture certificate")
    (runtime / "config.json").write_text(json.dumps({
        "active_gateway": "fixture", "gateways": {"fixture": {"url": HTTPS, "ca_path": str(cert)}},
    }))
    launch("valkey", ["valkey-server", "--bind", "127.0.0.1", "--port", "16384", "--save", "", "--appendonly", "no", "--dir", str(runtime)])
    until(lambda: queued() == 0, "private Valkey readiness")
    wait(launch("migrate", ["php", "artisan", "migrate", "--force", "--no-interaction"]), "isolated SQLite migrations", 45)
    wait(launch("seed", ["php", str(BUNDLE / "seed.php")]), "isolated fixture records")
    require(row("select count(*) from operations")[0] == 0, "empty Operations at baseline")
    require(row("select count(*) from tasks")[0] == 0 and row("select count(*) from instances")[0] == 0, "empty copy baseline")
    launch("php", ["php", "-S", "127.0.0.1:18431", "-t", "public"])
    launch("tls", ["php", str(BUNDLE / "tls-front.php"), "127.0.0.1:18443", "127.0.0.1:18431", str(cert), str(key)])
    until(lambda: curl("/up", "--fail").returncode == 0, "ordinary PHP HTTPS readiness")
    audit.write_text("")

    started = time.monotonic()
    key_name = f"equal-base-{owner}"
    cli = launch("cli", ["php", str(BUNDLE / "stock/apps/cli/orbit"), "proof:run", HEAD,
                         f"--base={HEAD}", f"--idempotency-key={key_name}", "--json", "--no-interaction"], cwd=BUNDLE / "stock/apps/cli")
    until(lambda: queued() == 1, "one ordinary CLI admission on the real Tasks queue")
    admitted_ms = round((time.monotonic() - started) * 1000, 3)
    admission = row("select id, status, state, input, parent_operation_id from operations")
    op_id, status, state, intent, parent = admission
    state, intent = operation_state(state), json.loads(intent)
    require(status == "running" and parent is None and intent["runs"] == [] and intent["commit"] == HEAD
            and intent["base"] == HEAD and intent["all"] is False, "admitted durable parent")
    require(state.get("proof_equal_base_evaluator") == ({"rust-v1": str(runtime / "evaluator")} if owner == "rust" else None), "durable evaluator binding")

    replay = curl("/api/v1/proof/run", "--write-out", "\n%{http_code}", "--header", "Accept: application/json",
                  "--header", "Content-Type: application/json", "--header", f"Idempotency-Key: {key_name}",
                  "--data", json.dumps({"commit": HEAD, "base": HEAD}, separators=(",", ":")))
    reply, status = replay.stdout.rsplit("\n", 1)
    require(replay.returncode == 0 and status == "202" and json.loads(reply)["data"]["id"] == op_id, "ordinary keyed replay")
    require(queued() == 1 and contents(audit) == [], "replay adds neither queued nor provider work")

    wait(launch("worker", ["php", "artisan", "queue:work", "gateway", "--queue=tasks", "--once", "--no-interaction"]), "stock queued job")
    wait(cli, "CLI skip exit")
    observed_ms = round((time.monotonic() - started) * 1000, 3)
    public = json.loads((runtime / "cli.out").read_text())
    require(public["id"] == op_id and public["status"] == "succeeded", "CLI terminal Operation")
    expected = {"commit": HEAD, "outcome": "nothing_to_prove", "reason": "proof.nothing_to_prove", "cases": [], "uncovered": [], "receipt_url": None}
    require(public["result"] == expected, "exact CLI result shape")
    status, intent, result, state, error = row("select status, input, result, state, error_code from operations")
    intent, state = json.loads(intent), operation_state(state)
    require(status == "succeeded" and error is None and json.loads(result) == expected
            and intent["runs"] == [] and intent["cases"] == [] and intent["selected_commands"] == [] and intent["uncovered"] == []
            and "batches" not in intent and "swamp_run_id" not in state and "engine" not in state, "exact stored selection and result")
    require(state.get("proof_equal_base_evaluator") == ({"rust-v1": str(runtime / "evaluator")} if owner == "rust" else None), "terminal evaluator binding")
    require(row("select count(*) from operations")[0] == 1 and row("select count(*) from failed_jobs")[0] == 0, "no child or failure rows")
    require(row("select count(*) from tasks")[0] == 0 and row("select count(*) from instances")[0] == 0, "no copy or cleanup rows")
    require(row("select count(*) from activity_log where command = 'proof:run'")[0] == 2, "ordinary admission and replay Activity")
    require(all(queued(f"orbit-gateway:queues:{queue}") == 0 for queue in ("tasks", "operations", "operation-starts", "operations-prompt")),
            "no additional queue work")
    php_access = contents(runtime / "php.err")
    require(sum("[202]: POST /api/v1/proof/run" in event for event in php_access) == 2, "both public admissions returned HTTP 202")
    tracked = contents(audit)
    expected_events = ["processing", "install", "mint", "commit", "branch", "compare", "root", "swamp_tree", "proof_tree"]
    if owner == "rust":
        expected_events.append("evaluator")
        evaluator_receipt = json.loads((runtime / "evaluator.stdout").read_text())
        require(evaluator_receipt == {"operation": op_id, "merge_base": HEAD, "selected": [], "proof_path_count": 1},
                "Rust derived a selection from the checked tree and interval")
    require(tracked == [*expected_events, "processed"], f"exact call trace {tracked}")
    return {"owner": owner, "operation": op_id, "result": expected, "calls": dict(collections.Counter(tracked)),
            "provider_order": tracked, "admissions_http_202": 2, "replay_same_id": True,
            "children": 0, "capacity_queries": 0, "product_swamp": 0, "executor_orders": 0,
            "admitted_ms": admitted_ms, "observed_ms": observed_ms, "source": (release / "source").read_text().strip()}


def run(owner):
    os.umask(0o077)
    processes = []
    connections = []
    with tempfile.TemporaryDirectory(prefix=f"runtime-{owner}-", dir=BUNDLE) as directory:
        runtime = Path(directory)
        try:
            with trap("127.0.0.2", 443, connections), trap("127.0.0.1", 14222, connections):
                result = exercise(owner, runtime, processes)
            require(connections == [], "no connection attempted to product Swamp or NATS")
        finally:
            for process in reversed(processes):
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=3)
    require(not runtime.exists() and all(process.poll() is not None for process in processes), "private process and file cleanup")
    result["cleanup"] = "verified"
    print(json.dumps(result, sort_keys=True), flush=True)
    print("trusted-equal-base-no-work passed cleanup=verified", flush=True)


if __name__ == "__main__":
    owner = sys.argv[1]
    require(owner in ("stock", "rust"), "fixture owner")
    run(owner)
