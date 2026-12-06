"""Exercise the actual Artisan command and inspect its independently running target."""
import hashlib
import http.client
import json
import re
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


def api(path):
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=tls, timeout=5)) as conn:
        conn.request("GET", "/api/v1/" + path, headers={"Accept": "application/json"})
        response = conn.getresponse()
        assert response.status == 200, response.status
        return json.load(response)["data"]


def read(*args):
    return run("sudo", "-n", *args)


def invocation():
    assert read("systemctl", "is-active", "orbit-agent.service").strip() == b"active"
    value = read("systemctl", "show", "-p", "InvocationID", "--value", "orbit-agent.service").strip()
    assert len(value) == 32
    return value


def recovery():
    run("ssh", "-F", "/dev/null", "-T", "-i", str(base / "recovery"), "-oIdentitiesOnly=yes",
        "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=3",
        "orbit@127.0.0.1", "sudo -n test -f /etc/orbit/agent/secret")


def authenticate(secret):
    with closing(http.client.HTTPConnection("127.0.0.2", 18431, timeout=5)) as conn:
        conn.request("GET", "/api/v1/agent/watch", headers={
            "Authorization": "Bearer " + secret.decode(), "Accept": "application/json",
        })
        return conn.getresponse().status


def admit():
    response = run("php", "artisan", "orbit:node-agent-rekey", "1", "--attempt=1")
    return int(re.fullmatch(rb"Agent rekey Operation #(\d+)\. Follow it with operation:show\.\s*", response)[1])


def wait_for_fact(after=None):
    for _ in range(35):
        with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
            row = db.execute("select max(confirmed_at) from node_facts where node_id=1 and kind='units'").fetchone()
        if row[0] and (after is None or row[0] > after):
            return row[0]
        time.sleep(1)
    raise AssertionError("authenticated unit observation missing")


old = (base / "old-secret").read_bytes()
assert (base / "recipient.json").is_file()
assert read("stat", "-c", "%u:%g:%a:%s", "/etc/orbit/executor/agent-rekey.key").strip() == b"0:0:600:32"
recovery()
before = invocation()
assert authenticate(old) == 200
old_fact = wait_for_fact()
started = time.monotonic()
op_id = admit()
assert admit() == op_id
for _ in range(120):
    if owner == "stock-php":
        run("php", str(base / "seed.php"), "reconcile")
    result = api(f"operations/{op_id}")
    if result["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    time.sleep(1)
terminal_ms = int((time.monotonic() - started) * 1000)
assert result["status"] == "succeeded", (result["status"], result["error_code"])
assert result["result"] == {"rekeyed": True, "restarted": True}
new = read("cat", "/etc/orbit/agent/secret")
assert old != new and authenticate(new) == 200 and authenticate(old) in (401, 403)
assert invocation() != before
assert read("stat", "-c", "%u:%g:%a:%h", "/etc/orbit/agent/secret").strip() == b"0:0:600:1"
recovery()

with closing(sqlite3.connect(base / "gateway.sqlite")) as db:
    row, = db.execute("select id, state, lock_key, finished_at from operations where kind='node.agent_rekey'")
    assert row[0] == op_id and row[2] is None
    state = json.loads(row[1])
    subprocess.run(["php", str(base / "seed.php"), "compare-agent-verifier"], input=new, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert db.execute("select count(*) from node_agent_rekey_transfers").fetchone() == (0,)
    graph = db.execute(
        "select action,status from operation_engine_steps where operation_id=? order by id", (op_id,)
    ).fetchall()

assert wait_for_fact(max(old_fact, row[3])) > row[3]

events = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
orders, receipts, reads = [[event for event in events if event["sid"] == sid] for sid in (3, 2, 4)]
native_run_id = None
native_steps = []
if owner == "rust":
    assert state["engine"]["owner"] == "rust" and state["swamp_run_id"] == f"engine-{op_id}"
    assert set(graph) == {(action, "done") for action in [
        "file.sealed.ensure", "systemd.unit.restart", "systemd.unit.read", "file.private.match"
    ]}
    assert len(graph) == 5 and len(orders) == len(receipts) == 2 and len(reads) == 3
    assert {event["body"]["action"] for event in reads} == {"systemd.unit.read", "file.private.match"}
    for order in orders + reads:
        assert order["signature_verified"] and order["body"]["operation"].startswith(f"{op_id}:")
    for order in reads:
        reply, = [event for event in events if event["sid"] == 5 and event["subject"] == order["reply"]]
        for field in ("operation", "action", "target"):
            assert reply["body"][field] == order["body"][field]
        assert reply["body"]["status"] == "output" and events.index(reply) > events.index(order)
        check, expected = (("matches", True) if order["body"]["action"] == "file.private.match"
                           else ("active_state", "active"))
        assert reply["body"]["output"][check] == expected
    for order in orders:
        receipt, = [event for event in receipts if order["body"]["nonce"] in event["headers"]]
        assert receipt["body"]["line"]["operation"] == order["body"]["operation"]
else:
    assert not (graph or orders or receipts or reads)
    native_run_id = str(UUID(state["swamp_run_id"]))
    history = json.loads(run("swamp", "workflow", "history", "get", native_run_id,
                             "--server", "ws://127.0.0.1:9418",
                             "--token-file", str(base / "user-read.token"), "--json"))
    job, = [job for job in history["jobs"] if job["name"] == "rekey"]
    assert job["status"] == "succeeded"
    native_steps = [step["name"] for step in job["steps"] if step["status"] == "succeeded"]
    keys = run("swamp", "vault", "list-keys", "orbit-control-inputs", "--repo-dir", str(base / "repo"), "--json")
    assert b"node-agent-rekey-1-1" not in keys

public = json.dumps(result).encode()
assert hashlib.sha256(new).hexdigest().encode() not in public
for path in base.glob("*.log"):
    if path.is_file():
        public += read("cat", str(path))
assert all(secret not in public for secret in (old, new))

print(json.dumps({
    "owner": owner, "status": result["status"], "terminal_ms": terminal_ms,
    "normalized_result": result["result"], "native_run_id": native_run_id, "native_steps": native_steps,
    "signed_orders": len(orders), "signed_receipts": len(receipts), "signed_reads": len(reads),
    "replay_same_operation": True, "new_invocation": True, "verifier_promoted": True,
    "previous_verifier_retired": True, "agent_authenticated": True, "private_handoff_retired": True,
    "private_file_metadata_matches": True, "independent_recovery_verified": True,
    "independent_recipient_verified": True, "no_secret_spill": True,
}))
