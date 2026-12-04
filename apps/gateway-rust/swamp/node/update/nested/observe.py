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
from pathlib import Path
from uuid import UUID

base = Path(sys.argv[1])
owner = sys.argv[2]
root = Path("/mnt/fixture/apps")
ctx = ssl.create_default_context(cafile=str(base / "cert.pem"))


def request(path, data=None, expected=200):
    with closing(http.client.HTTPSConnection("127.0.0.2", 18443, context=ctx, timeout=8)) as conn:
        conn.request(
            "GET" if data is None else "PATCH",
            "/api/v1/" + path,
            body=None if data is None else json.dumps(data),
            headers={
                "Accept": "application/json",
                "Content-Type": "application/json",
                "Idempotency-Key": "paired-apps-root",
            },
        )
        response = conn.getresponse()
        obj = json.load(response)
        assert response.status == expected and obj["meta"]["request_id"], (
            response.status, obj.get("error", {}).get("code")
        )
        return obj["data"]


assert not root.exists()
before = request("nodes/1")["settings"]
assert before["apps"]["path"] == "/mnt/previous-apps"
assert before["instance_host"] is True
previous_file = Path(before["apps"]["path"]) / "fixture.txt"
previous = previous_file.read_bytes(), previous_file.stat()
patch = {"apps": {"path": str(root)}}
started = time.monotonic()
op_id = request("nodes/1", patch, expected=202)["id"]
for _ in range(45):
    if owner == "stock-php":
        subprocess.run(["php", str(base / "seed.php"), "reconcile"], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    result = request(f"operations/{op_id}")
    if result["status"] in {"succeeded", "failed", "cancelled"}:
        break
    time.sleep(1)
terminal_ms = int((time.monotonic() - started) * 1000)
assert result["status"] == "succeeded", (result["status"], result["error_code"])
assert result["result"] == {"prepared": True}
after = request("nodes/1")["settings"]
assert after == {**before, **patch}
metadata = root.lstat()
assert stat.S_ISDIR(metadata.st_mode) and stat.S_IMODE(metadata.st_mode) == 0o755
assert (metadata.st_uid, metadata.st_gid) == (os.getuid(), os.getgid())
current = previous_file.read_bytes(), previous_file.stat()
assert current[0] == previous[0]
assert (current[1].st_ino, current[1].st_mode, current[1].st_mtime_ns) == (
    previous[1].st_ino, previous[1].st_mode, previous[1].st_mtime_ns
)
assert request("nodes/1", patch, expected=202)["id"] == op_id

with sqlite3.connect(base / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    rows = db.execute("select * from operations where kind='node.update'").fetchall()
    assert len(rows) == 1
    row = rows[0]
    assert row["lock_key"] is None
    state = json.loads(row["state"])
    steps = db.execute("select name, action, status from operation_engine_steps where operation_id=? order by id", (op_id,)).fetchall()

events = [json.loads(line) for line in (base / "wire.log").read_text().splitlines() if line.startswith("{")]
orders = [event for event in events if event["sid"] == 3]
receipts = [event for event in events if event["sid"] == 2]
reads = [event for event in events if event["sid"] == 4]
run_id = state["swamp_run_id"]
native_steps = []
if owner == "rust":
    assert run_id == f"engine-{op_id}" and state["engine"]["owner"] == "rust"
    assert "swamp_start" not in state
    assert [tuple(step) for step in steps] == [
        ("verify-parent-0", "file.read", "done"),
        ("verify-parent-1", "file.read", "done"),
        ("verify-account", "account.read", "done"),
        ("prepare-apps-root", "file.ensure", "done"),
        ("verify-apps-root", "file.read", "done"),
    ]
    assert len(orders) == len(receipts) == 1 and len(reads) == 7, (len(orders), len(receipts), len(reads))
    assert all(event["signature_verified"] for event in orders + reads)
    order = orders[0]["body"]
    receipt = receipts[0]["body"]["line"]
    assert order["action"] == receipt["action"] == "file.ensure"
    assert order["operation"] == receipt["operation"] == f"{op_id}:prepare-apps-root"
    assert order["target"] == receipt["target"] == "1"
    assert order["input"]["path"] == str(root) and order["input"]["state"] == "directory"
    assert order["nonce"] in receipts[0]["headers"] and receipt["status"] == "applied"
    verify = reads[-1]["body"]
    assert verify["action"] == "file.read" and verify["input"] == {"path": str(root)}
    assert verify["operation"] == f"{op_id}:verify-apps-root"
    assert events.index(orders[0]) < events.index(receipts[0]) < events.index(reads[-1])
    run_id = None
else:
    UUID(run_id)
    assert not steps and orders == receipts == reads == []
    history = subprocess.run(
        ["swamp", "workflow", "history", "get", run_id, "--server", "ws://127.0.0.1:9418",
         "--token-file", str(base / "user-read.token"), "--json"],
        check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    native_steps = ["Create the apps folder", "Check owner and mode"]
    assert all(step in history.stdout.decode() for step in native_steps)

print(json.dumps({
    "owner": owner, "status": result["status"], "http_status": 202, "result": result["result"],
    "native_run_id": run_id, "native_steps": native_steps,
    "replay_same_operation": True, "settings_match": True,
    "mode": "0755", "uid": metadata.st_uid, "gid": metadata.st_gid,
    "signed_orders": len(orders), "signed_receipts": len(receipts), "signed_reads": len(reads),
    "terminal_ms": terminal_ms,
}))
