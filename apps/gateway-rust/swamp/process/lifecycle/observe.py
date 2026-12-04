"""Drive the ordinary API and inspect the isolated target independently."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
directory = base / "runs" / name
fx = str(base / "fixture/fx")
application = "paired-worker"
control = "orbit-process-1-chart-worker.service"
poll_interval = 0.25


def target(*args):
    return subprocess.check_output([fx, "target", name, "--", *args], text=True)


def unit_state(unit):
    properties = "LoadState,ActiveState,SubState,UnitFileState,MainPID,ControlPID,ControlGroup,Job,InvocationID"
    return dict(line.split("=", 1) for line in
                target("systemctl", "show", f"--property={properties}", "--", unit).splitlines())


def request(path, method="GET", body=None, key=None):
    command = [fx, "in", name, "--", "curl", "--max-time", "8", "-sS", "--interface", "10.231.0.1",
               "-H", "Accept: application/json", "-X", method, "-w", "\n%{http_code}"]
    if body is not None:
        command += ["-H", "Content-Type: application/json", "--data", json.dumps(body)]
    if key is not None:
        command += ["-H", f"Idempotency-Key: {name}-{key}"]
    raw, status = subprocess.check_output([*command, "http://10.231.0.1:18431/api/v1" + path], text=True).rsplit("\n", 1)
    return int(status), json.loads(raw)


def operation(kind, path, method, body=None, replay=True):
    started = time.monotonic()
    status, envelope = request(path, method, body, kind)
    assert status == 202, (kind, status, envelope.get("error", {}).get("code"))
    accepted = time.monotonic()
    operation_id = envelope["data"]["id"]
    if replay:
        repeated, result = request(path, method, body, kind)
        assert repeated == 202 and result["data"]["id"] == operation_id, (kind, repeated)
    until = accepted + 75
    while time.monotonic() < until:
        code, result = request(f"/operations/{operation_id}")
        assert code == 200
        data = result["data"]
        if data["status"] in ("succeeded", "failed", "cancelled", "interrupted"):
            break
        time.sleep(poll_interval)
    assert data["kind"] == kind and data["status"] == "succeeded", (
        kind, data["status"], data.get("error_code"))
    return operation_id, data, round((accepted - started) * 1000), round((time.monotonic() - accepted) * 1000)


def process():
    with sqlite3.connect(directory / "gateway.sqlite") as db:
        return db.execute(
            "select id,status,desired_state,systemd_activation_hash,systemd_activation_pending "
            "from processes where name=?", (application,)).fetchone()


def evidence(operation_id):
    with sqlite3.connect(directory / "gateway.sqlite") as db:
        state, fence = db.execute("select state,lock_key from operations where id=?", (operation_id,)).fetchone()
        steps = db.execute("select name,action,status from operation_engine_steps where operation_id=? order by id",
                           (operation_id,)).fetchall()
    state = json.loads(state)
    assert fence is None
    assert (state.get("engine", {}).get("owner") == "rust") == (owner == "rust")
    run_id = state["swamp_run_id"]
    assert run_id
    if owner == "php":
        assert not steps and not run_id.startswith("engine-")
        history = json.loads(subprocess.check_output(
            ["swamp", "workflow", "history", "get", run_id, "--repo-dir", str(directory / "swamp"), "--json"],
            text=True,
        ))
        assert history["status"] == "succeeded"
        succeeded = [step["name"] for job in history["jobs"] for step in job["steps"] if step["status"] == "succeeded"]
        return {"stock_run": run_id, "stock_steps": succeeded}
    wire = [json.loads(line) for line in (directory / "delivery.log").read_text().splitlines() if line.startswith("{")]
    journal = [json.loads(line) for line in target("cat", "/var/lib/orbit/executor/journal").splitlines()
               if line.startswith("{")]
    assert steps
    actions = []
    for step, action, step_status in steps:
        if step_status == "skipped":
            continue
        assert step_status == "done", (step, step_status)
        identity = f"{operation_id}:{step}"
        orders = [event for event in wire if event["sid"] in (3, 4) and event["body"]["operation"] == identity]
        receipts = [event["body"]["line"] for event in wire if event["sid"] == 2 and
                    event["body"]["line"].get("operation") == identity]
        assert orders and all(item["signature_verified"] for item in orders), step
        assert all(item["body"]["action"] == action for item in orders)
        read = orders[0]["sid"] == 4
        if not read:
            assert receipts and all(
                item["action"] == action and item["target"] == orders[0]["body"]["target"] for item in receipts
            ), step
            completed = [item for item in journal if item.get("operation") == identity and item.get("record") == "done"]
            assert any(item["nonce"] == orders[0]["body"]["nonce"] and
                       item["outcome"]["status"] == receipts[0]["status"] for item in completed), step
        actions.append({"step": step, "action": action, "orders": len(orders),
                        **({"read_outcome": "done"} if read else {"receipts": len(receipts)})})
    return {"engine_run": run_id, "receipted_steps": actions}


def record(result, facts):
    operation_id, operation_data, admission_ms, settle_ms = result
    row = {"operation": operation_id, "owner": owner, "admission_ms": admission_ms, "settle_ms": settle_ms,
           "poll_interval_ms": int(poll_interval * 1000), "worker": evidence(operation_id),
           "parity": {"kind": operation_data["kind"], "result": operation_data["result"], **facts}}
    rows.append(row)
    (base / f"{owner}.json").write_text(json.dumps(rows, separators=(",", ":")))


rows = []
create = operation("process.create", "/processes", "POST",
                   {"target_type": "node", "target_id": 2, "name": application, "runtime": "systemd",
                    "command": ["/bin/sleep", "infinity"], "start": False})
process_id, status, desired, first_hash, pending = process()
assert (status, desired, pending) == ("active", "stopped", 0) and first_hash
unit = f"orbit-process-{process_id}-{application}.service"
unit_path = f"/etc/systemd/system/{unit}"
created = unit_state(unit)
assert create[1]["result"] == {"ready": True, "state": "inactive"}
assert (created["LoadState"], created["ActiveState"], created["UnitFileState"], created["MainPID"]) == (
    "loaded", "inactive", "disabled", "0")
assert target("stat", "-c", "%u %g %a", unit_path).strip() == "0 0 644"
unit_content = target("cat", unit_path)
assert "/bin/sleep" in unit_content and "infinity" in unit_content
record(create, {"load": "loaded", "active": "inactive", "boot": "disabled", "mode": "0644",
                "unit": unit_content})

operation("process.start", f"/processes/{process_id}/start", "POST", {}, replay=False)
before = unit_state(unit)
assert (before["ActiveState"], before["UnitFileState"]) == ("active", "enabled") and before["InvocationID"]
update = operation("process.update", f"/processes/{process_id}", "PATCH", {"command": ["/bin/sleep", "3000"]})
after = unit_state(unit)
assert update[1]["result"] == {"ready": True, "state": "active"}
assert (after["ActiveState"], after["UnitFileState"]) == ("active", "enabled")
assert after["InvocationID"] and after["InvocationID"] != before["InvocationID"]
_, status, desired, updated_hash, pending = process()
assert (status, desired, pending) == ("active", "running", 0) and updated_hash and updated_hash != first_hash
argv = target("cat", f'/proc/{after["MainPID"]}/cmdline').strip("\0").split("\0")
assert argv == ["/bin/sleep", "3000"]
record(update, {"load": "loaded", "active": "active", "boot": "enabled", "argv": argv,
                "unit": target("cat", unit_path)})

destroy = operation("process.destroy", f"/processes/{process_id}", "DELETE", replay=False)
gone = unit_state(unit)
assert destroy[1]["result"] == {"ready": True} and process() is None
assert (gone["LoadState"], gone["ActiveState"], gone["SubState"], gone["UnitFileState"]) == (
    "not-found", "inactive", "dead", "")
assert (gone["MainPID"], gone["ControlPID"], gone["ControlGroup"], gone["Job"]) == ("0", "0", "", "")
target("sh", "-ec", 'test ! -e "$1" && test ! -L "$1" && test ! -L "/etc/systemd/system/multi-user.target.wants/$2"',
       "_", unit_path, unit)
assert unit_state(control)["ActiveState"] == "active"
record(destroy, {"load": "not-found", "active": "inactive", "main_pid": 0, "control_pid": 0,
                 "control": "active"})
