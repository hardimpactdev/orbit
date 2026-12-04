"""Assert ordinary Gateway responses, signed evidence and independent systemd state."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
directory = base / "runs" / name
fx = str(base / "fixture/fx")
fixture = json.loads((directory / "fixture.json").read_text())
process = "orbit-process-1-chart-worker.service"


def unit_state(unit):
    stdout = subprocess.check_output(
        [fx, "target", name, "--", "systemctl", "show", unit,
         "-p", "LoadState", "-p", "ActiveState", "-p", "UnitFileState", "-p", "InvocationID", "-p", "MainPID"],
        text=True,
    )
    return dict(line.split("=", 1) for line in stdout.splitlines())


def request(path, verb=None):
    command = [fx, "in", name, "--", "curl", "--max-time", "8", "-sS", "--interface", "10.231.0.1",
               "-H", "Accept: application/json", "-w", "\n%{http_code}"]
    if verb:
        command += ["-H", "Content-Type: application/json", "-H", f"Idempotency-Key: {name}-{verb}", "--data", "{}"]
    raw, status = subprocess.check_output([*command, "http://10.231.0.1:18431/api/v1" + path], text=True).rsplit("\n", 1)
    return int(status), json.loads(raw)


rows = []
for verb in ("start", "restart", "stop", "activate"):
    schedule = verb == "activate"
    unit = f'orbit-schedule-{fixture["schedule"]}.timer' if schedule else process
    path = f'/schedules/{fixture["schedule"]}/activate' if schedule else f"/processes/1/{verb}"
    kind = "schedule.enable" if schedule else f"process.{verb}"
    print(f"{owner} {kind}", flush=True)
    before = unit_state(unit)
    status, envelope = request(path, verb)
    assert status == 202, (status, envelope.get("error", {}).get("code"))
    accepted = time.monotonic()
    op_id = envelope["data"]["id"]
    replay, same = request(path, verb)
    assert replay == 202 and same["data"]["id"] == op_id
    while time.monotonic() - accepted < 45:
        code, result = request(f"/operations/{op_id}")
        assert code == 200
        data = result["data"]
        if data["status"] not in ("queued", "running", "waiting"):
            break
        time.sleep(0.5)
    elapsed = round((time.monotonic() - accepted) * 1000)
    assert data["kind"] == kind and data["status"] == "succeeded", (data["status"], data.get("error_code"))
    assert data["result"]["ready"] is True
    after = unit_state(unit)
    assert before["LoadState"] == after["LoadState"] == "loaded"
    starts = verb in ("start", "activate")
    stops = verb == "stop"
    assert (before["ActiveState"], before["UnitFileState"]) == (("inactive", "disabled") if starts else ("active", "enabled"))
    assert (after["ActiveState"], after["UnitFileState"]) == (("inactive", "disabled") if stops else ("active", "enabled"))
    if not schedule:
        assert (int(after["MainPID"]) == 0) == stops
        if not stops:
            assert after["InvocationID"] and after["InvocationID"] != before["InvocationID"]
    else:
        sibling = unit_state(f'orbit-schedule-{fixture["sibling"]}.timer')
        assert (sibling["ActiveState"], sibling["UnitFileState"]) == ("inactive", "disabled")
    with sqlite3.connect(directory / "gateway.sqlite") as db:
        state, fence = db.execute("select state,lock_key from operations where id=?", (op_id,)).fetchone()
        state = json.loads(state)
        assert fence is None and state["swamp_run_id"] == f"engine-{op_id}"
        assert (state["engine"].get("owner") == "rust") == (owner == "rust")
        steps = db.execute("select name,action,status,output from operation_engine_steps where operation_id=? order by id", (op_id,)).fetchall()
        assert len(steps) == (2 if verb == "restart" else 1)

    wire = [json.loads(line) for line in (directory / "delivery.log").read_text().splitlines() if line.startswith("{")]
    journal_text = subprocess.check_output([fx, "target", name, "--", "cat", "/var/lib/orbit/executor/journal"], text=True)
    journal = [json.loads(line) for line in journal_text.splitlines() if line.startswith("{")]
    actions = []
    for step, action, step_status, output in steps:
        assert step_status == "done"
        identity = f"{op_id}:{step}"
        orders = [event for event in wire if event["sid"] == 3 and event["body"]["operation"] == identity]
        receipts = [event["body"]["line"] for event in wire if event["sid"] == 2 and event["body"]["line"].get("operation") == identity]
        assert len(orders) == len(receipts) == 1 and orders[0]["signature_verified"]
        order, = [event["body"] for event in orders]
        receipt, = receipts
        assert order["action"] == receipt["action"] == action and order["target"] == receipt["target"]
        done, = [entry for entry in journal if entry["operation"] == identity and entry["record"] == "done"]
        assert done["nonce"] == order["nonce"] and done["outcome"]["status"] == receipt["status"]
        if verb == "restart" and step == "restart":
            assert order["input"]["expect_invocation"] == before["InvocationID"]
            assert json.loads(output)["invocation_id"] == after["InvocationID"]
        actions.append(action)
    parity = {"kind": kind, "http": status, "replay": replay, "result": data["result"],
              "before": [before["ActiveState"], before["UnitFileState"]],
              "after": [after["ActiveState"], after["UnitFileState"]], "actions": actions}
    rows.append({"owner": owner, "sequence": op_id, "elapsed_ms": elapsed, "parity": parity})
    print(json.dumps(rows[-1], separators=(",", ":")), flush=True)

(base / f"{owner}.json").write_text(json.dumps(rows))
