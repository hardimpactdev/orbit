"""Compare the native registration and its receipt-bound member against the same systemd fixture."""

import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
from uuid import UUID

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
directory = base / "runs" / name
fx = str(base / "fixture/fx")


def target(*args):
    return subprocess.check_output([fx, "target", name, "--", *args], text=True)


def request(route, body=None):
    command = ["curl", "--max-time", "12", "--noproxy", "*", "-sS", "-H", "Accept: application/json", "-w", "\n%{http_code}"]
    if body is not None:
        command += ["-H", "Content-Type: application/json", "-H", f"Idempotency-Key: {name}-register", "--data", json.dumps(body)]
    raw, status = target(*command, "http://10.231.0.1:18431/api/v1" + route).rsplit("\n", 1)
    return int(status), json.loads(raw)


with sqlite3.connect(directory / "gateway.sqlite") as db:
    project_id, checkout = db.execute("select project_id, checkout_path from instances").fetchone()

started = time.monotonic()
body = {
    "project_id": project_id, "source_path": checkout, "setup": True,
}
status, envelope = request("/instances/register", body)
assert status == 202, (status, envelope.get("error", {}).get("code"))
operation_id = envelope["data"]["id"]
accepted = time.monotonic()
replayed, replay = request("/instances/register", body)
assert replayed == 202 and replay["data"]["id"] == operation_id, replayed
for _ in range(260):
    code, envelope = request(f"/operations/{operation_id}")
    assert code == 200
    data = envelope["data"]
    if data["status"] in ("succeeded", "failed", "cancelled", "interrupted"):
        break
    time.sleep(0.25)
assert data["status"] == "succeeded", (data["status"], data.get("error_code"), data.get("failed_step"))
assert data["kind"] == "instance.register" and data["result"]["registered"] is True

with sqlite3.connect(directory / "gateway.sqlite") as db:
    state, fence = db.execute("select state,lock_key from operations where id=?", (operation_id,)).fetchone()
    state = json.loads(state)
    assert db.execute("select count(*) from operations").fetchone()[0] == 1
    instance, first_setup = db.execute("select status, first_setup_pending from instances").fetchone()
    process_id, process, desired, hash_value, pending = db.execute(
        "select id,status,desired_state,systemd_activation_hash,systemd_activation_pending from processes"
    ).fetchone()
    steps = db.execute(
        "select name,action,status from operation_engine_steps where operation_id=? order by id", (operation_id,),
    ).fetchall()

run = state["swamp_run_id"]
UUID(run)
assert fence is None and (instance, first_setup, process, desired, pending) == ("active", 0, "active", "running", 0)
assert len(hash_value) == 64
indexed = subprocess.check_output(
    [fx, "in", name, "--", "php", str(base / "indexed.php"),
     str(base / "releases" / owner / "apps/gateway"), str(directory), run], text=True,
).strip()
assert indexed == "succeeded", indexed
if owner == "rust":
    engine = state["engine"]
    assert engine["owner"] == "rust" and engine["receipt_plan"]["native_run"] == run
    assert engine["receipt_outcome"]["status"] == "succeeded"
    assert all(status in ("done", "skipped") for _, _, status in steps)
    done = {name: action for name, action, status in steps if status == "done"}
    assert done["confirm-account"] == "account.read" and done["check-mount"] == "file.read"
    assert done["apply-unit"] == "systemd.unit.ensure" and done["verify-unit"] == "systemd.unit.read"
    wire = [json.loads(line) for line in (directory / "delivery.log").read_text().splitlines() if line.startswith("{")]
    for step, action in done.items():
        identity = f"{operation_id}:{step}"
        orders = [event for event in wire if event["sid"] in (3, 4) and event["body"]["operation"] == identity]
        assert orders and all(event["signature_verified"] and event["body"]["action"] == action for event in orders), step
        if orders[0]["sid"] == 3:
            receipts = [event["body"]["line"] for event in wire if event["sid"] == 2 and
                        event["body"]["line"].get("operation") == identity]
            assert receipts and all(receipt["action"] == action and receipt["target"] == orders[0]["body"]["target"]
                                    for receipt in receipts), step
else:
    assert not steps and "engine" not in state

unit = f"orbit-process-{process_id}-registration-worker.service"
output = target("systemctl", "show", "--property=LoadState,ActiveState,SubState,UnitFileState,MainPID", "--", unit)
observed = dict(line.split("=", 1) for line in output.splitlines())
assert [observed[key] for key in ("LoadState", "ActiveState", "SubState", "UnitFileState")] == ["loaded", "active", "running", "disabled"]
assert int(observed["MainPID"]) > 0
path = f"/etc/systemd/system/{unit}"
assert target("stat", "-c", "%u %g %a", path).strip() == "0 0 644"
content = target("cat", path)
assert "\nUser=orbit\n" in content and "/__orbit_process_account_home__" not in content
assert "/bin/sleep" in content and "infinity" in content
summary = {
    "owner": owner, "operation": operation_id, "native_run": run,
    "admission_ms": round((accepted - started) * 1000), "settle_ms": round((time.monotonic() - accepted) * 1000),
    "step_count": len(steps), "indexed_step": indexed,
    "parity": {"result": data["result"], "instance_status": instance, "process_status": process,
               "desired": desired, "boot": observed["UnitFileState"], "unit": content, "activation_hash": hash_value},
}
(base / f"{owner}.json").write_text(json.dumps(summary, separators=(",", ":")))
