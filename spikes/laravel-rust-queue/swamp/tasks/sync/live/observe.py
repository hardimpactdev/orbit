"""Observe the admitted operation and its durable receipt-backed steps."""
import http.client
import json
from pathlib import Path
import sqlite3
import sys
import time

base = Path(sys.argv[1])
port = int((base / "gateway-port").read_text())
fixture = json.loads((base / "fixture.json").read_text())


def request(path, status, data=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    headers = {"Accept": "application/json", "Content-Type": "application/json", "Idempotency-Key": "task-sync-live"}
    try:
        connection.request("GET" if data is None else "POST", "/api/v1/" + path,
                           None if data is None else json.dumps(data), headers)
        response = connection.getresponse()
        value = json.load(response)
        assert response.status == status, (path, response.status, value.get("error", {}).get("code"))
        return value["data"]
    finally:
        connection.close()


started = time.monotonic()
operation = request("tasks/1/sync", 202, {})["id"]
for attempt in range(150):
    row = request(f"operations/{operation}", 200)
    if row["status"] in {"succeeded", "failed", "cancelled"}:
        break
    time.sleep(.5)
assert row["status"] == "succeeded", (row["status"], row.get("error", {}).get("code"))
assert row["result"]["default_commit"] == fixture["new"]
assert row["result"]["branch_commit"] == fixture["old"]
assert row["result"]["behind_by"] == 1
with sqlite3.connect(base / "gateway.sqlite") as db:
    raw_state, lock_key = db.execute("SELECT state, lock_key FROM operations WHERE id = ?", (operation,)).fetchone()
    state = json.loads(raw_state)
    steps = db.execute(
        "SELECT name, status, sends FROM operation_engine_steps WHERE operation_id = ? AND node_id = 210",
        (operation,),
    ).fetchall()
assert lock_key is None, "Terminal operation retained its fence"
assert state["engine"].get("owner", "php") == base.name.replace("stock", "php"), "Incorrect engine owner"
assert state["swamp_run_id"] == f"engine-{operation}", "Incorrect engine run binding"
signed = sorted(name for name, status, count in steps if status == "done" and count == 1)
assert len(signed) == 12, signed
assert all(count == 0 or count == 1 for _, _, count in steps)
assert request("tasks/1/sync", 202, {})["id"] == operation
(base / "result.json").write_text(json.dumps({
    "result": row["result"], "signed_steps": signed, "operation_id": operation, "owner": base.name,
    "request_through_keyed_replay_ms": round((time.monotonic() - started) * 1000), "public_polls": attempt + 1,
}))
print("sync_live=passed")
