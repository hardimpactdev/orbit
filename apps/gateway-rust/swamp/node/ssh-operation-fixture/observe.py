"""Public HTTP and independent host, bus and persistence checks in the private fixture."""
import hashlib
import http.client
import json
import os
import sqlite3
import ssl
import stat
import subprocess
import sys
import time
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path
from uuid import UUID, uuid4

base = Path(sys.argv[1])
owner = sys.argv[2]
proof = (base / "proof").read_text().strip()
inventory = proof == "base_inventory"
reverb = not inventory and (base / "subscribed").exists()
worker_owned = owner == "rust" or reverb
node = 17 if inventory else 1
kind = "node." + proof
operation_path = f"nodes/{node}/" + ("base-inventory" if inventory else "ssh-access/converge")
tls = ssl.create_default_context(cafile=str(base / "cert.pem"))


def api(path, method="GET", status=200, key=None):
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=tls, timeout=10)) as conn:
        headers = {"Accept": "application/json"}
        if key:
            headers["Idempotency-Key"] = key
        body = None
        if not inventory and path == operation_path and method == "POST":
            headers["Content-Type"] = "application/json"
            body = "{}"
        conn.request(method, "/api/v1/" + path, body=body, headers=headers)
        response = conn.getresponse()
        payload = json.load(response)
    assert response.status == status and payload["meta"]["request_id"], (
        response.status, payload.get("error", {}).get("code")
    )
    return payload["data"]


def replay_over_mcp(key, operation_id):
    body = json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "node-ssh-access-converge",
            "arguments": {"node": node, "Idempotency-Key": key},
        },
    })
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=tls, timeout=10)) as conn:
        conn.request("POST", "/mcp", body=body, headers={
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        })
        response = conn.getresponse()
        assert response.status == 200, response.status
        reply = json.load(response)["result"]
    assert not reply.get("isError", False)
    assert json.loads(reply["content"][0]["text"])["operation"]["id"] == operation_id


def ingest_fact():
    # The agent request takes the target's peer address directly, in this namespace.
    stamp = datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")
    body = json.dumps({
        "kind": "host", "observed_at": stamp,
        "data": {"os": "fixture", "arch": "x86_64", "filesystems": [
            {"mount": "/", "size": 100_000_000_000, "free": 90_000_000_000, "observed_at": stamp, "stale": False}
        ]},
    })
    with closing(http.client.HTTPConnection("127.0.0.2", 18431, source_address=("127.0.0.3", 0), timeout=5)) as conn:
        conn.request("POST", "/api/v1/agent/facts", body=body, headers={
            "Authorization": "Bearer " + (base / "fact-token").read_text(),
            "Content-Type": "application/json", "Accept": "application/json",
        })
        response = conn.getresponse()
        assert response.status == 204, response.status
    return stamp


def output(*args):
    return subprocess.check_output(args, stderr=subprocess.DEVNULL).decode()


def database():
    connection = sqlite3.connect(base / "gateway.sqlite")
    connection.row_factory = sqlite3.Row
    return closing(connection)


def verify_routing_switch(mode):
    identity = str(uuid4())
    switchback = mode == "switchback"
    headers = {
        "Accept": "application/json", "Content-Type": "application/json",
        "X-Orbit-Request-Id": identity, "Idempotency-Key": "ssh-pair-initial",
    }
    with closing(http.client.HTTPConnection("127.0.0.2", 18431, timeout=10)) as conn:
        conn.request("POST", "/api/v1/" + operation_path, body="{}", headers=headers)
        response = conn.getresponse()
        payload = json.load(response)
    with database() as db:
        operation, = db.execute("select id, status from operations where kind=?", (kind,)).fetchall()
        activity, = db.execute("select status, error_code from activity_log where request_id=?", (identity,)).fetchall()
    assert operation["status"] == "succeeded"
    if switchback:
        assert response.status == 202 and payload["data"]["id"] == operation["id"]
        assert tuple(activity) == ("succeeded", None)
    else:
        assert response.status == 503 and payload["error"]["code"] == "node.gateway_unavailable"
        assert tuple(activity) == ("failed", "node.gateway_unavailable")
    verdict_path = base / "observation.json"
    verdict = json.loads(verdict_path.read_text())
    verdict[mode] = True
    verdict_path.write_text(json.dumps(verdict))


if len(sys.argv) > 3:
    verify_routing_switch(sys.argv[3])
    sys.exit(0)

if inventory:
    fact_time = ingest_fact()
else:
    keyfile = Path("/home/orbit/.ssh/authorized_keys")
    before = keyfile.stat(), keyfile.read_bytes()
    assert before[1] == (base / "operator.pub").read_bytes()
    assert (base / "id.pub").read_bytes() not in before[1]

started = time.monotonic()
op_id = api(operation_path, "POST", 202, "ssh-pair-initial")["id"]
for _ in range(90):
    if owner == "stock-php":
        subprocess.run(["php", str(base / "seed.php"), "reconcile"], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    result = api(f"operations/{op_id}")
    if result["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    time.sleep(1)
terminal_ms = int((time.monotonic() - started) * 1000)
assert result["status"] == "succeeded", (result["status"], result["error_code"])
assert api(operation_path, "POST", 202, "ssh-pair-initial")["id"] == op_id
if not inventory:
    assert api(operation_path, "POST", 202, "ssh-pair-reuse")["id"] == op_id
    replay_over_mcp("ssh-pair-initial", op_id)
    if owner == "rust":
        ingress = (base / "rust-ingress.log").read_text().splitlines()
        accepted = [json.loads(line.split(" ", 1)[1]) for line in ingress if line.startswith("family-ingress ")]
        assert sum(row[:2] == ["POST", "/api/v1/" + operation_path] and row[-1] == 202
                   for row in accepted) == 4

with database() as db:
    row, = db.execute("select * from operations where kind=?", (kind,)).fetchall()
    assert row["id"] == op_id and row["lock_key"] is None
    state = json.loads(row["state"])
    saved = json.loads(row["input"])
    graph = db.execute(
        "select name, action, status, output from operation_engine_steps where operation_id=?", (op_id,)
    ).fetchall()
    if not inventory:
        footprint, = db.execute("select ssh_access_digest from node_footprints where node_id=?", (node,)).fetchone()
        assert footprint == saved["intent"]["digest"]

native_steps = []
native_job = None
run_id = state["swamp_run_id"]
ssh_log = (base / "sshd.log").read_text()
logins = ssh_log.count("Accepted publickey for orbit")
observations = {}
verifier_retired_at_terminal = None
if inventory:
    data = result["result"]
    doctor = data.pop("doctor")
    assert data["node_id"] == node and data["profile"] == "services"
    assert data["agent_secret_match"] == {"status": "ok", "match": True}
    assert data["files"]["/etc/orbit/agent/secret"] == {
        "status": "ok", "owner": "root", "group": "root", "mode": "0600", "type": "regular",
    }
    assert data["files"]["/etc/orbit/agent/config.toml"]["digest"]["matches_intent"] is False
    assert doctor["facts"]["host"]["fresh_for_capture"] is True
    assert doctor["facts"]["units"]["fresh_for_capture"] is False
    assert doctor["facts"]["ufw"]["fresh_for_capture"] is False
    assert datetime.fromisoformat(doctor["facts"]["host"]["observed_at"]) == datetime.fromisoformat(fact_time)
    assert doctor["doctor_fresh_for_capture"] is False
    secret = (base / "fact-token").read_bytes()
    verifier = hashlib.sha256(secret).hexdigest()
    public = json.dumps(result) + row["input"] + row["state"]
    assert verifier not in public and secret.decode() not in public
    assert output("sudo", "-n", "sha256sum", "/etc/orbit/agent/secret").split()[0] == (
        base / "secret-before"
    ).read_text().strip()
    assert not graph and logins == 1
    if owner == "rust":
        assert "verifier" not in saved["rust_ssh"]
        verifier_retired_at_terminal = True
    else:
        copy = saved["execution_secrets"]["verifier"]
        keys = output("swamp", "vault", "list-keys", copy["vault"], "--repo-dir", str(base / "repo"), "--json")
        # Stock keeps its vault copy after success. The cleanup job removes the
        # whole disposable vault and verifies that the fixture directory is gone.
        verifier_retired_at_terminal = copy["key"] not in keys
    # Compare stable public observations. Uptime, apt cache age and capture timestamps vary across runs.
    for field in ("captured_at", "uptime", "apt_cache"):
        del data[field]
    observations = {
        "report_digest": hashlib.sha256(json.dumps(data, sort_keys=True).encode()).hexdigest(),
        "collector_logins": logins, "secret_match_only": True,
        "target_secret_unchanged": True, "independent_doctor": True,
    }
else:
    assert result["result"] == {"ssh_access_ready": True}
    metadata = keyfile.stat()
    key = (base / "id.pub").read_bytes()
    assert keyfile.read_bytes() == before[1] + key
    assert (metadata.st_mode, metadata.st_uid, metadata.st_gid) == (
        before[0].st_mode, before[0].st_uid, before[0].st_gid
    )
    assert stat.S_IMODE(metadata.st_mode) == 0o600 and metadata.st_nlink == 1
    assert logins >= (1 if worker_owned else 2)
    if worker_owned:
        assert logins == 1
    # Force a second independent pinned connection. The OpenSSH log confirms
    # the prior operation login authenticated against the managed file itself.
    assert "found at /home/orbit/.ssh/authorized_keys:2" in ssh_log
    subprocess.run([
        "/usr/bin/ssh", "-F", "/dev/null", "-T", "-i", str(base / "id"),
        "-oIdentitiesOnly=yes", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oControlPath=none",
        "-oGlobalKnownHostsFile=/dev/null", "-oUserKnownHostsFile=/home/orbit/.ssh/known_hosts",
        "orbit@127.0.0.1", "/usr/bin/true",
    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    observations = {"ready": True, "footprint_digest_matches": True, "preserved_operator_line": True,
                    "mode": "0600", "metadata_matches": True, "fresh_pinned_login": True}

events = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
orders = [event for event in events if event["sid"] == 3]
receipts = [event for event in events if event["sid"] == 2]
if worker_owned:
    assert run_id == f"engine-{op_id}" and state["engine"]["owner"] == "rust"
    assert "swamp_start" not in state
    if not inventory:
        assert [tuple(step) for step in graph] == [
            ("append-authorized-key", "ssh.authorized_key.ensure", "done", "1")
        ]
        order, = orders
        receipt, = receipts
        wire, line = order["body"], receipt["body"]["line"]
        assert order["signature_verified"] and wire["nonce"] in receipt["headers"]
        assert order["subject"] == "orbit.node.1.orders" and receipt["subject"] == "orbit.receipts.1"
        assert wire["operation"] == line["operation"] == f"{op_id}:append-authorized-key"
        assert wire["action"] == line["action"] == "ssh.authorized_key.ensure"
        assert wire["target"] == line["target"] == str(node)
        assert wire["input"]["path"] == "/home/orbit/.ssh/authorized_keys"
        assert line["status"] == "applied" and line["changes"] == 1
        assert events.index(order) < events.index(receipt)
    run_id = None
else:
    UUID(run_id)
    assert not graph
    native_job = "inventory" if inventory else "ssh_access"
    native_steps = ["Publish the inventory"] if inventory else ["Log in with Swamp identity"]
    history = json.loads(output(
        "swamp", "workflow", "history", "get", run_id, "--server", "ws://127.0.0.1:9418",
        "--token-file", str(base / "user-read.token"), "--json",
    ))
    job, = [job for job in history["jobs"] if job["name"] == native_job]
    assert job["status"] == "succeeded"
    for name in native_steps:
        assert any(step["name"] == name and step["status"] == "succeeded" for step in job["steps"])

if inventory or not worker_owned:
    assert orders == receipts == []
if reverb:
    broadcast_path = base / "reverb.jsonl"
    with database() as db:
        activities = db.execute(
            "select id, request_id, status from activity_log where command=? order by id",
            ("node:ssh-access:converge",),
        ).fetchall()
    assert len(activities) == 4 and len({row["request_id"] for row in activities}) == 4
    activity_index = {row["id"]: index for index, row in enumerate(activities)}
    assert all(row["status"] == "succeeded" for row in activities)
    for _ in range(100):
        records = [json.loads(line) for line in broadcast_path.read_text().splitlines()] if broadcast_path.exists() else []
        operation_events = [record for record in records if record["type"].startswith("operation.")
                            and record["data"]["kind"] == kind]
        activity_events = [record for record in records if record["type"].startswith("activity.")
                           and record["data"]["command"] == "node:ssh-access:converge"]
        if len(activity_events) >= 8 and any(record["data"]["status"] == "succeeded" for record in operation_events):
            break
        time.sleep(0.1)
    assert len(activity_events) == 8
    for row in activities:
        assert [(record["type"], record["data"]["status"]) for record in activity_events
                if record["id"] == row["id"]] == [
                    ("activity.created", "running"), ("activity.updated", "succeeded")
                ]
    assert operation_events[0]["type"] == "operation.created"
    assert operation_events[-1]["data"]["status"] == "succeeded"

    def public_projection(record):
        data = dict(record["data"])
        if record["type"].startswith("activity."):
            id = activity_index[data["id"]]
            assert data["request_id"] == activities[id]["request_id"]
            data["request_id"] = str(id)
            data["duration_ms"] = data["duration_ms"] is not None
            del data["occurred_at"]
        else:
            assert data["id"] == op_id
            id = 0
        data["id"] = id
        assert record["at"] and record["id"] == record["data"]["id"]
        return {"type": record["type"], "id": id, "data": data}

    observations["reverb_activity"] = [public_projection(record) for record in activity_events]
    observations["reverb_operation"] = [public_projection(record) for record in operation_events]

if reverb:
    refusals = [
        ("127.0.0.7", "{}", 403, "peer.identity_unknown"),
        ("127.0.0.8", "{}", 403, "peer.identity_unknown"),
        ("127.0.0.3", "{}", 403, "node_access.required"),
        ("127.0.0.1", '{"unexpected":true}', 422, "validation.failed"),
    ]
    for peer, body, status, code in refusals:
        identity = str(uuid4())
        with closing(http.client.HTTPConnection(
            "127.0.0.2", 18431, source_address=(peer, 0), timeout=10,
        )) as conn:
            conn.request("POST", "/api/v1/" + operation_path, body=body, headers={
                "Accept": "application/json", "Content-Type": "application/json",
                "X-Orbit-Request-Id": identity,
            })
            response = conn.getresponse()
            assert response.status == status and json.load(response)["error"]["code"] == code
        with database() as db:
            row, = db.execute(
                "select command, status, error_code from activity_log where request_id=?",
                (identity,),
            ).fetchall()
            assert tuple(row) == ("node:ssh-access:converge", "failed", code)
            assert db.execute("select count(*) from operations").fetchone()[0] == 1
    observations["public_refusals"] = [code for _, _, _, code in refusals]

print(json.dumps({
    "owner": owner, "status": "succeeded", "http_status": 202, "native_run_id": run_id,
    "native_steps": native_steps, "native_job": native_job, "replay_same_operation": True,
    "observations": observations, "signed_orders": len(orders), "signed_receipts": len(receipts),
    "terminal_ms": terminal_ms,
    **({"verifier_retired_at_terminal": verifier_retired_at_terminal} if inventory else {}),
}))
