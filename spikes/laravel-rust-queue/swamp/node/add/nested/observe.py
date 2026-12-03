"""Public enrollment and independent checks of the disposable synthetic peer."""
import base64
import hashlib
import http.client
import json
import sqlite3
import ssl
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path

base = Path(sys.argv[1])
owner = sys.argv[2]
tls = ssl.create_default_context(cafile=str(base / "cert.pem"))


def api(path, method="GET", status=200, key=None, body=None):
    headers = {"Accept": "application/json"}
    if key:
        headers["Idempotency-Key"] = key
    if body is not None:
        headers["Content-Type"] = "application/json"
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=tls, timeout=10)) as conn:
        conn.request(method, "/api/v1/" + path, headers=headers,
                     body=json.dumps(body) if body is not None else None)
        response = conn.getresponse()
        payload = json.load(response)
    assert response.status == status and payload["meta"]["request_id"], (
        response.status, payload.get("error", {}).get("code")
    )
    return payload["data"]


def reconcile():
    subprocess.run(["php", str(base / "seed.php"), "reconcile"], check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def snapshot():
    return [(path.read_bytes(), path.stat().st_mode, path.stat().st_uid, path.stat().st_gid)
            for path in (base / "enrollment-authorized-keys", base / "tunnel")]


before = snapshot()
algorithm, key, *_ = (base / "host.pub").read_text().split()
fingerprint = "SHA256:" + base64.b64encode(hashlib.sha256(base64.b64decode(key)).digest()).decode().rstrip("=")
body = dict(name="mac-fixture", platform="macos", public_ssh_host="127.0.0.3",
            public_ssh_port=22517, wireguard_ip="127.0.0.3", user="orbit",
            orbit_user="orbit", host_key_fingerprint=fingerprint)
def enroll(key, body):
    started = time.monotonic()
    op_id = api("nodes", "POST", 202, key, body)["id"]
    for _ in range(45):
        reconcile()
        result = api(f"operations/{op_id}")
        if result["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
            break
        time.sleep(1)
    elapsed = int((time.monotonic() - started) * 1000)
    assert api("nodes", "POST", 202, key, body)["id"] == op_id
    return op_id, result, elapsed


def failed_projection(op_id, result, phase):
    assert (result["status"], result["failed_step"]) == ("failed", phase), (
        result["status"], result["error_code"], result["failed_step"]
    )
    with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
        node_id, lock_key = db.execute(
            "select target_id, lock_key from operations where id=?", (op_id,)
        ).fetchone()
        assert lock_key is None
        assert result["result"] == {"id": node_id, "enrolled": False, "failed_step": phase}
        return db.execute("""select status, architecture, ssh_host_fingerprint
                             from nodes where id=?""", (node_id,)).fetchone()


reads_file = base / "reads"
wrong_pin = {**body, "host_key_fingerprint": "SHA256:" + "A" * 43}
pin_op, pin_result, _ = enroll("mac-wrong-pin", wrong_pin)
assert failed_projection(pin_op, pin_result, "Require approved host key") == ("failed", None, None)
assert pin_result["error_code"] == "node.ssh_host_key_mismatch"
assert reads_file.read_text().splitlines() == (["bootstrap-host-key"] if owner == "stock-php" else [])
reads_file.write_text("")

op_id, result, terminal_ms = enroll("mac-pair", body)
assert result["status"] == "succeeded", (result["status"], result["error_code"], result["failed_step"])
with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
    node_id, lock_key, saved = db.execute(
        "select target_id, lock_key, state from operations where id=?", (op_id,)
    ).fetchone()
    state = json.loads(saved)
    assert lock_key is None and result["result"] == {"id": node_id, "enrolled": True}
    assert db.execute("select count(*) from operation_engine_steps where operation_id=?", (op_id,)).fetchone() == (0,)
    node = db.execute("""select platform, architecture, status, user, wireguard_ip,
                                ssh_host_key_type, ssh_host_key, ssh_host_fingerprint
                         from nodes where id=?""", (node_id,)).fetchone()
    assert node == ("macos", "arm64", "active", "orbit", "127.0.0.3", algorithm, key, fingerprint)
    assert db.execute("select count(*) from node_roles where node_id=?", (node_id,)).fetchone() == (0,)
    publications = db.execute("select count(*) from operations where kind='node.worker_known_hosts'").fetchone()[0]
    assert publications == 1
run_id = state["swamp_run_id"]
if owner == "rust":
    assert run_id == f"engine-{op_id}" and state["engine"]["owner"] == "rust"
    assert "swamp_start" not in state and "node_outcome" not in state["engine"]
else:
    assert "engine" not in state
reads = reads_file.read_text().splitlines()
if owner == "stock-php":
    assert reads.pop(0) == "bootstrap-host-key"
assert reads == ["bootstrap-uname", "managed-uname", "managed-ifconfig"], reads
reads_file.write_text("")

arch_op, arch_result, _ = enroll("mac-wrong-architecture", {**body, "architecture": "x86_64"})
assert failed_projection(arch_op, arch_result, "Bind the Node identity") == ("active", "arm64", fingerprint)
assert reads_file.read_text().splitlines() == (
    ["bootstrap-host-key", "bootstrap-uname"] if owner == "stock-php" else ["bootstrap-uname"]
)
assert snapshot() == before
with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
    assert db.execute("select count(*) from operations where kind='node.worker_known_hosts'").fetchone() == (1,)
wire = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
print(json.dumps({
    "owner": owner, "status": result["status"], "run_id": run_id, "terminal_ms": terminal_ms,
    "physical_macos": False, "automatic_publication_count": publications,
    "observations": {"architecture": node[1], "host_pin_matches": True, "reads": reads,
                     "synthetic_peer_files_unchanged": True, "replay_same_operation": True,
                     "root_hold_released": True, "result": {"enrolled": True},
                     "wrong_pin": pin_result["error_code"], "failed_new_node_recorded": True,
                     "wrong_architecture": arch_result["error_code"], "prior_identity_preserved": True},
    "signed_orders": sum(event["sid"] == 3 for event in wire),
    "signed_receipts": sum(event["sid"] == 2 for event in wire),
}))
