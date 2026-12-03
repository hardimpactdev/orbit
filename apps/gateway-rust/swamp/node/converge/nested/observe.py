"""Compare stock converge to the independent signed checks on an already converged target."""
import hashlib
import http.client
import json
import os
import sqlite3
import ssl
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path
from uuid import UUID

base = Path(sys.argv[1])
owner = sys.argv[2]
tls = ssl.create_default_context(cafile=str(base / "cert.pem"))


def run(*args):
    return subprocess.check_output(args, stderr=subprocess.DEVNULL)


def api(path, method="GET", status=200):
    headers = {"Accept": "application/json"}
    body = None
    if method == "POST":
        body = '{"base":true}'
        headers |= {"Idempotency-Key": "converge-base-pair", "Content-Type": "application/json"}
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=tls, timeout=10)) as conn:
        conn.request(method, "/api/v1/" + path, body=body, headers=headers)
        response = conn.getresponse()
        payload = json.load(response)
    assert response.status == status and payload["meta"]["request_id"], (
        response.status, payload.get("error", {}).get("code")
    )
    return payload["data"]


def digest(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def target():
    fields = dict(line.split("=", 1) for line in Path("/usr/lib/os-release").read_text().splitlines() if "=" in line)
    return {
        "platform": [fields["ID"], fields["VERSION_ID"].strip('"'), os.uname().machine],
        "agent_binary": digest("/usr/local/bin/orbit-agent"),
        "agent_unit": run("sudo", "-n", "systemctl", "is-active", "orbit-agent.service").decode().strip(),
        "invocation": run("sudo", "-n", "systemctl", "show", "-p", "InvocationID", "--value",
                          "orbit-agent.service").strip(),
        "cli_target": os.readlink("/usr/local/bin/orbit"),
        "cli_binary": digest("/usr/local/bin/orbit"),
    }


def neighbors(db):
    return [db.execute(sql).fetchall() for sql in [
        "select * from nodes where id<>1 order by id",
        "select * from node_roles order by id",
        "select * from instances order by id",
        "select * from tools order by id",
    ]]


held = json.loads((base / "held-digests.json").read_text())["digests"]
before = target()
assert before["platform"] == ["ubuntu", "26.04", "x86_64"]
assert before["agent_binary"] == digest(base / "agent")
assert before["agent_unit"] == "active" and len(before["invocation"]) == 32
assert before["cli_target"] == "orbit-0.11115.0" and before["cli_binary"] == digest(base / "cli")
with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
    prior = neighbors(db)

started = time.monotonic()
op_id = api("nodes/1/converge", "POST", 202)["id"]
for _ in range(120):
    if owner == "stock-php":
        run("php", str(base / "seed.php"), "reconcile")
    result = api(f"operations/{op_id}")
    if result["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    time.sleep(1)
terminal_ms = int((time.monotonic() - started) * 1000)
assert result["status"] == "succeeded", (result["status"], result["error_code"])
assert api("nodes/1/converge", "POST", 202)["id"] == op_id
assert target() == before

with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
    row, = db.execute("select id, state, lock_key from operations where kind='node.converge'")
    assert row[0] == op_id and row[2] is None
    state = json.loads(row[1])
    digests, full = db.execute("select converge_digests,converge_digests_full from nodes where id=1").fetchone()
    assert json.loads(digests) == held and full == 1
    assert neighbors(db) == prior
    graph = db.execute(
        "select name,action,status,output from operation_engine_steps where operation_id=? order by id", (op_id,)
    ).fetchall()

normalized = result["result"]
normalized.pop("elapsed_seconds")
for phase in normalized["phases"]:
    phase.pop("elapsed_seconds")
assert normalized["outcome"] == "succeeded" and normalized["changed"] == 0
assert normalized["cleanup_complete"] is True and normalized.pop("digests") == held
normalized["held_digest_phases"] = sorted(held)
assert [(phase["name"], phase["status"], phase["changed"]) for phase in normalized["phases"]] == [
    ("input", "succeeded", 0), *[(phase, "unchanged", 0) for phase in
                                ("agent", "software", "roles", "tools", "network")],
    ("check", "succeeded", 0),
]

events = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
orders, receipts, reads = [[event for event in events if event["sid"] == sid] for sid in (3, 2, 4)]
assert not orders and not receipts
native_run_id = None
native_steps = []
checks = []
if owner == "rust":
    assert state["engine"]["owner"] == "rust" and state["swamp_run_id"] == f"engine-{op_id}"
    checks = [
        ("verify-platform", "platform.read"),
        ("verify-agent-file", "file.read"),
        ("verify-agent-unit", "systemd.unit.read"),
        ("verify-cli-link", "file.read"),
        ("verify-cli-file", "symlink.digest.read"),
    ]
    assert [(name, action, status) for name, action, status, _ in graph] == [
        (name, action, "done") for name, action in checks
    ]
    assert len(reads) == 5 and len({event["body"]["nonce"] for event in reads}) == 5
    for event, (name, action) in zip(reads, checks, strict=True):
        assert event["signature_verified"] and event["body"]["operation"] == f"{op_id}:{name}"
        assert event["body"]["action"] == action and event["subject"] == "orbit.node.1.reads"
    replies = []
    for order in reads:
        reply, = [event for event in events if event["sid"] == 5 and event["subject"] == order["reply"]]
        for field in ("operation", "action", "target"):
            assert reply["body"][field] == order["body"][field]
        assert reply["body"]["status"] == "output" and events.index(reply) > events.index(order)
        replies.append(reply["body"]["output"])
    platform, agent, unit, link, cli = replies
    assert [platform["id"], platform["version_id"], platform["architecture"]] == before["platform"]
    assert agent["sha256"] == before["agent_binary"] and unit["active_state"] == before["agent_unit"]
    assert link["listing"]["target"] == cli["target"] == before["cli_target"]
    assert cli["sha256"] == before["cli_binary"]
else:
    assert not graph and not reads
    native_run_id = str(UUID(state["swamp_run_id"]))
    history = json.loads(run("swamp", "workflow", "history", "get", native_run_id,
                             "--server", "ws://127.0.0.1:9418",
                             "--token-file", str(base / "user-read.token"), "--json"))
    assert history["status"] == "succeeded"
    native_steps = [step["name"] for job in history["jobs"] for step in job["steps"]
                    if step["status"] == "succeeded"]
    assert {"Check the Node", "Report Node converge"} <= set(native_steps)

verifier = hashlib.sha256((base / "old-secret").read_bytes()).hexdigest().encode()
assert verifier not in json.dumps(result).encode()

print(json.dumps({
    "owner": owner, "status": result["status"], "terminal_ms": terminal_ms,
    "normalized_result": normalized, "native_run_id": native_run_id, "native_steps": native_steps,
    "signed_orders": len(orders), "signed_receipts": len(receipts), "signed_reads": len(reads),
    "signed_checks": [name for name, _ in checks], "replay_same_operation": True,
    "mutation_phases_unchanged": True, "held_digests_match": True, "platform_matches": True,
    "agent_binary_matches": True, "agent_unit_active": True, "cli_pin_matches": True,
    "neighbors_unchanged": True, "no_secret_spill": True,
}))
