"""Compare a recorded continuation with admitted settings and signed receipts."""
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
    headers = {"Accept": "application/json", "Content-Type": "application/json", "Idempotency-Key": "task-copy-turn-live"}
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
payload = {"role": "implementer", "prompt": "Reply with the proof phrase."}
operation = request(f"tasks/{task}/turn", 202, payload)["id"]
for attempt in range(220):
    row = request(f"operations/{operation}", 200)
    if row["status"] in {"succeeded", "failed", "cancelled", "interrupted"}:
        break
    time.sleep(.5)
timeout = fixture["mode"] == "timeout"
assert row["status"] == ("failed" if timeout else "succeeded"), (row["status"], row.get("error", {}).get("code"))
result = row["result"]
assert result["t3_thread_id"] == fixture["thread"]
assert result["sent"] is True
assert result["launched"] is not timeout and result["ended"] is not timeout
assert isinstance(result["run_id"], str) if not timeout else result["run_id"] is None
if timeout:
    assert result["state"] == "failed" and result["error_code"] == "tasks.turn_timeout"
    assert result["reply"] is None and "the group holds until the next turn" in result["error"]
else:
    assert result["state"] == "done" and result["reply"] == "Paired continuation."
assert result["provider_instance"] == "codexMedium" and result["model"] == "gpt-5.2"
with sqlite3.connect(base / "gateway.sqlite") as db:
    raw_state, raw_input, fence = db.execute(
        "SELECT state, input, lock_key FROM operations WHERE id = ?", (operation,)).fetchone()
    db.row_factory = sqlite3.Row
    threads = db.execute("SELECT * FROM agent_threads").fetchall()
    db.row_factory = None
    steps = db.execute(
        "SELECT name,status,sends FROM operation_engine_steps WHERE operation_id=? ORDER BY id", (operation,)).fetchall()
assert len(threads) == 1
thread = dict(threads[0])
assert thread["id"] == result["agent_id"] and thread["external_id"] == fixture["thread"]
assert thread["state"] == result["state"] and thread["runtime_key"] == f'instance:{fixture["instance"]}'
assert thread["role"] == "implementer" and thread["external_id_admission"] == "confirmed"
# The two disposable legs allocate different IDs and observe at different times.
thread["external_id"] = "admitted-thread"
thread["runtime_key"] = "admitted-copy"
thread = {key: value for key, value in thread.items() if not key.endswith("_at") and key != "id"}
result = {**result, "t3_thread_id": "admitted-thread",
          "run_id": "admitted-run" if result["run_id"] is not None else None}
del result["agent_id"]
assert fence is None
state = json.loads(raw_state)
intent = json.loads(raw_input)
assert intent["turn"]["thread"] == "continue"
assert intent["turn"]["t3_thread_id"] == fixture["thread"]
signed = [name for name, status, sends in steps if status == "done" and sends > 0]
if base.name == "rust":
    assert state["engine"]["owner"] == "rust"
    assert signed == (["send-turn"] if timeout else ["send-turn", "observe-turn"]), steps
    assert all(sends == 0 for name, _, sends in steps if name == "stop-turn")
else:
    assert state.get("engine", {}).get("owner") != "rust"
    assert not steps
assert request(f"tasks/{task}/turn", 202, payload)["id"] == operation
(base / "result.json").write_text(json.dumps({
    "operation": operation, "owner": base.name,
    "observed": result, "thread": thread,
    "signed_steps": signed, "seconds": round(time.monotonic() - started, 2),
}))
print("copy_turn_live=passed")
