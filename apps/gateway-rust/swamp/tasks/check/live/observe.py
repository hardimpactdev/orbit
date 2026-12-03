"""Compare a recorded baseline with independent facts read from the guest."""
import http.client
import json
from pathlib import Path
import sqlite3
import sys
import time

base = Path(sys.argv[1])
port = int((base / "gateway-port").read_text())
fixture = json.loads((base / "fixture.json").read_text())
task = int((base / "task").read_text())


def request(path, status, data=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    headers = {"Accept": "application/json", "Content-Type": "application/json", "Idempotency-Key": "task-check-live"}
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
operation = request(f"tasks/{task}/check", 202, {"phase": "baseline"})["id"]
for attempt in range(220):
    row = request(f"operations/{operation}", 200)
    if row["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    time.sleep(.5)
assert row["status"] == "succeeded", (row["status"], row.get("error", {}).get("code"))
result = row["result"]
assert result["outcome"] == "passed" and result["exit_code"] == 0
assert result["head_before"] == result["head"] == fixture["head"]
assert result["tree_before"] == result["tree"] == fixture["tree"]
assert result["changed_paths"] == []
with sqlite3.connect(base / "gateway.sqlite") as db:
    raw_state, fence = db.execute("SELECT state, lock_key FROM operations WHERE id = ?", (operation,)).fetchone()
    status, head, tree, code = db.execute("SELECT status, head_after, tree_after, exit_code FROM task_checks").fetchone()
    steps = db.execute("SELECT name,status,sends FROM operation_engine_steps WHERE operation_id=? ORDER BY id", (operation,)).fetchall()
assert (status, head, tree, code) == ("passed", fixture["head"], fixture["tree"], 0)
assert fence is None
state = json.loads(raw_state)
if base.name == "rust":
    assert state["engine"]["owner"] == "rust"
    assert [name for name, status, sends in steps if status == "done" and sends > 0] == [
        "snapshot-before", "launch-check", "observe-check", "remove-check", "snapshot-after",
    ], steps
else:
    assert state.get("engine", {}).get("owner") != "rust"
    assert not steps
assert request(f"tasks/{task}/check", 202, {"phase": "baseline"})["id"] == operation
(base / "result.json").write_text(json.dumps({
    "operation": operation, "owner": base.name,
    "observed": {key: result[key] for key in ["outcome", "exit_code", "head", "tree", "changed_paths", "output"]},
    "signed_steps": [name for name, status, sends in steps if status == "done" and sends > 0],
    "seconds": round(time.monotonic() - started, 2),
}))
print("check_live=passed")
