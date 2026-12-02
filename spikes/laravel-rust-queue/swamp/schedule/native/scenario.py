"""Drive normal Gateway routes and verify the two owners' durable effects."""
import json
from pathlib import Path
import secrets
import sqlite3
import sys
import time
from urllib.error import HTTPError
from urllib.request import build_opener, ProxyHandler, Request

base, directory, owner = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
db = sqlite3.connect(directory / "gateway.sqlite")
opener = build_opener(ProxyHandler({}))
origin = "http://10.231.0.1:18431/api/v1"
sentinel = "private-native-fixture-sentinel"
command = f'test "$USER" = orbit && printf "%s\\n" "{sentinel}" >> "$HOME/.native-schedule-proof" && echo native-schedule-journal'
phase = "configure"

def require(condition, failure):
    if not condition:
        raise AssertionError(failure)

def request(method, path, status, payload=None, key=None):
    headers = {"Accept": "application/json"}
    if payload is not None:
        headers["Content-Type"] = "application/json"
    if key is not None:
        headers["Idempotency-Key"] = key
    req = Request(origin + path, json.dumps(payload).encode() if payload is not None else None, headers, method=method)
    try:
        response = opener.open(req, timeout=35)
    except HTTPError as error:
        response = error
    with response:
        body = response.read()
        require(response.code == status, f"expected HTTP {status}, got {response.code}")
        return json.loads(body)["data"] if status < 400 else None

def operation(method, path, kind, payload=None, key=None):
    row = request(method, path, 202, payload, key)
    require(row["kind"] == kind and row["status"] == "succeeded", "expected terminal operation")
    require(row["result"] == {"ready": True}, "expected ready result")
    require(sentinel not in json.dumps(row), "command bytes in operation envelope")
    return row["id"]

def definition(name):
    row = db.execute(
        "SELECT id,swamp_workflow_id,desired_timer_state,status FROM schedules WHERE name=?", [name]
    ).fetchone()
    require(row is not None and row[3] == "active", "active definition missing")
    return row

def stock_trigger(repo, schedule):
    config = repo / ".swamp/serve.yaml"
    return config.is_file() and f"schedule-{schedule}:" in config.read_text()


def trigger_state(schedule, enabled):
    if owner == "rust":
        count = db.execute("SELECT count(*) FROM schedule_native_effective WHERE schedule_id=?", [schedule]).fetchone()[0]
        require(count == int(enabled), "effective native trigger differs")
        return db.execute("SELECT trigger_epoch FROM schedule_native_definitions WHERE schedule_id=?", [schedule]).fetchone()[0]
    require(stock_trigger(directory / "swamp", schedule) == enabled, "effective stock trigger differs")
    return None


def create(name, enabled, calendar):
    path = "/schedules"
    payload = {"target_type": "node", "target_id": 2, "name": name, "calendar": calendar,
               "command": command, "timeout_seconds": 15, "start": enabled}
    key = secrets.token_hex(16)
    first = operation("POST", path, "schedule.create", payload, key)
    schedule, stock_workflow, desired, _ = definition(name)
    require(desired == ("enabled" if enabled else "disabled"), "desired state differs")
    if owner == "rust":
        require(stock_workflow is None, "Rust created a Swamp workflow")
        row = db.execute("SELECT command,runtime_owner FROM schedules WHERE id=?", [schedule]).fetchone()
        require(row[0] == "" and row[1] == "rust_schedule_v1", "protected owner row missing")
        material = db.execute("SELECT content FROM schedule_native_material WHERE schedule_id=?", [schedule]).fetchone()
        require(material is not None and sentinel not in material[0], "protected definition material missing")
        armed = db.execute("SELECT count(*) FROM schedule_native_effective WHERE schedule_id=?", [schedule]).fetchone()[0]
        require(armed == int(enabled), "effective trigger differs")
    else:
        require(stock_workflow is not None, "stock workflow missing")
        repo = directory / "swamp"
        workflow = repo / f"workflows/workflow-schedule-{schedule}.yaml"
        capsule = repo / f".swamp/secrets/local_encryption/orbit-control-inputs/schedule-command-{schedule}.enc"
        require(workflow.is_file() and capsule.is_file(), "stock workflow or vault copy missing")
        content = workflow.read_text()
        require(sentinel not in content and f"schedule-command-{schedule}" in content, "stock workflow material differs")
        require(stock_trigger(repo, schedule) == enabled, "stock effective trigger differs")
    require(operation("POST", path, "schedule.create", payload, key) == first, "create replay changed operation")
    repeat = operation("POST", path, "schedule.create", payload)
    require(repeat != first and definition(name)[:2] == (schedule, stock_workflow), "repeat changed definition")
    request("POST", path, 409, payload | {"timeout_seconds": 16})
    return schedule, first

def destroy(schedule, first):
    path = f"/schedules/{schedule}"
    key = secrets.token_hex(16)
    removed = operation("DELETE", path, "schedule.destroy", key=key)
    require(operation("DELETE", path, "schedule.destroy", key=key) == removed, "destroy replay changed operation")
    request("GET", path, 404)
    require(request("GET", f"/operations/{first}", 200)["status"] == "succeeded", "create history removed")
    if owner == "rust":
        for table in ("schedule_native_material", "schedule_native_definitions", "schedule_native_triggers"):
            count = db.execute(f"SELECT count(*) FROM {table} WHERE schedule_id=?", [schedule]).fetchone()[0]
            require(count == 0, "native definition, trigger or material remains")
    else:
        repo = directory / "swamp"
        require(not (repo / f"workflows/workflow-schedule-{schedule}.yaml").exists(), "stock workflow remains")
        require(not (repo / f".swamp/secrets/local_encryption/orbit-control-inputs/schedule-command-{schedule}.enc").exists(), "stock vault copy remains")
        require(not stock_trigger(repo, schedule), "stock trigger remains")


def main():
    global phase
    started = time.monotonic()
    if owner == "rust":
        while not db.execute("SELECT 1 FROM schedule_native_lease WHERE expires_at > unixepoch()").fetchone():
            require(time.monotonic() - started < 12, "Rust cron lease unavailable")
            time.sleep(.25)
    phase = "disabled-create"
    disabled, first = create("native-disabled", False, "0 * * * * *")
    phase = "disabled-destroy"
    destroy(disabled, first)
    phase = "enabled-create"
    now = int(time.time())
    second = (now + 18) % 60
    enabled, first = create("native-enabled", True, f"{second} * * * * *")
    phase = "disable-enable"
    epoch = trigger_state(enabled, True)
    operation("POST", f"/schedules/{enabled}/disable", "schedule.disable")
    trigger_state(enabled, False)
    operation("POST", f"/schedules/{enabled}/activate", "schedule.enable")
    rearmed = trigger_state(enabled, True)
    if owner == "rust":
        require(rearmed == epoch + 1, "re-arming did not advance the trigger epoch")
    phase = "first-due-fire"
    stop = time.monotonic() + 55
    while True:
        row = db.execute("SELECT last_run_status FROM schedules WHERE id=?", [enabled]).fetchone()
        if row == ("success",):
            break
        require(row != ("error",) and time.monotonic() < stop, "automatic fire did not succeed")
        time.sleep(.35)
    history = db.execute("SELECT id,status,input,state,triggered_by FROM operations WHERE kind='schedule.run'").fetchall()
    require(len(history) == 1 and history[0][1] == "succeeded", "expected one terminal fire operation")
    require(sentinel not in history[0][2] + history[0][3], "command bytes in durable fire history")
    fire_id, _, _, raw_state, trigger = history[0]
    state = json.loads(raw_state)
    require(trigger == "schedule", "operation lacks automatic-fire attribution")
    steps = 0
    if owner == "rust":
        claim = db.execute("SELECT disposition,operation_id FROM schedule_native_fires WHERE schedule_id=?", [enabled]).fetchall()
        require(claim == [("admitted", fire_id)], "expected one exact durable slot claim")
        require(state.get("engine", {}).get("owner") == "rust", "automatic fire escaped Rust ownership")
        records = db.execute("SELECT action,status FROM operation_engine_steps WHERE operation_id=? ORDER BY id", [fire_id]).fetchall()
        require(records == [(f"systemd.transient.exec.{verb}", "done") for verb in ("start", "read", "stop")],
                "expected three signed transient receipts")
        steps = len(records)
        parent = state.get("swamp_run_id")
    else:
        stock_fire = state.get("swamp_fire", {})
        require(stock_fire.get("workflow_id") == definition("native-enabled")[1], "projected stock fire belongs to another workflow")
        parent = stock_fire.get("run_id")
    require(isinstance(parent, str) and parent, "fire identity is missing")
    phase = "manual-run"
    manual = request("POST", f"/schedules/{enabled}/run", 202, key=secrets.token_hex(16))
    require(manual["kind"] == "schedule.run" and manual["id"] != fire_id, "manual Run reused automatic fire")
    stop = time.monotonic() + 30
    while manual["status"] in ("queued", "running", "waiting"):
        require(time.monotonic() < stop, "manual Run did not settle")
        time.sleep(.25)
        manual = request("GET", f"/operations/{manual['id']}", 200)
    require(manual["status"] == "succeeded" and manual["result"] == {"ready": True}, "manual Run failed")
    if owner == "rust":
        manual_claim = db.execute("SELECT trigger_epoch,disposition FROM schedule_native_fires WHERE operation_id=?", [manual["id"]]).fetchone()
        require(manual_claim == (None, "admitted"), "manual Run has an automatic slot")
    phase = "enabled-destroy"
    destroy(enabled, first)
    require(request("GET", f"/operations/{history[0][0]}", 200)["status"] == "succeeded", "fire history removed")
    (directory / "scenario.json").write_text(json.dumps({
        "owner": owner, "enabled": enabled, "disabled": disabled,
        "fire_id": parent, "receipt_steps": steps,
        "elapsed_ms": round(1000 * (time.monotonic() - started)),
        "parity": {"create_status": 202, "active_enabled": True, "active_disabled": True,
                   "create_replay": True, "stable_repeat": True, "changed_spec_conflict": 409,
                   "automatic_fire_operations": 1, "manual_run_operations": 1, "trigger_rearmed": True, "fire_history_private": True,
                   "effective_trigger_verified": True, "material_retired": True,
                   "destroy_status": 202, "destroy_replay": True, "history_retained": True},
    }))

try:
    main()
except AssertionError as error:
    (directory / "scenario-failure").write_text(f"{phase}: {error}\n")
    raise SystemExit(1)
except Exception as error:
    (directory / "scenario-failure").write_text(f"{phase}: {type(error).__name__}\n")
    raise SystemExit(1)
