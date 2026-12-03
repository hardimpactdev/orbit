"""Drive Schedule routes and independently observe the real guest."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time
import traceback
import uuid

base = Path(sys.argv[1])
instance = int(sys.argv[2])
db = sqlite3.connect(base / "gateway.sqlite")
origin = "https://power-gateway.test:18443/api/v1"


def guest(*args, input_text=None):
    return subprocess.run(
        ["incus", "--project", "orbit-instances", "exec", f"instance-{instance}", "--", *args],
        input=input_text, text=True, capture_output=True, timeout=15, check=True,
    ).stdout


def request(method, path, status, payload=None, error_code=None):
    command = [
        "curl", "--noproxy", "*", "--silent", "--show-error", "--max-time", "10",
        "--resolve", "power-gateway.test:18443:127.0.0.1",
        "--cacert", str(base / "ca/root.pem"), "--request", method,
        "--header", "Accept: application/json", "--header", "Idempotency-Key: " + uuid.uuid4().hex,
        "--write-out", "\n%{http_code}", origin + path,
    ]
    if payload is not None:
        command += ["--header", "Content-Type: application/json", "--data", json.dumps(payload)]
    response, code = subprocess.check_output(command, text=True, timeout=12).rsplit("\n", 1)
    body = json.loads(response)
    if int(code) != status:
        error = body.get("error", {})
        raise RuntimeError(f"{method} {path} returned HTTP {code} ({error.get('code', 'unknown')})")
    if error_code is not None:
        assert body.get("error", {}).get("code") == error_code
    return body.get("data")


def apply(method, path, verb, payload=None):
    accepted = request(method, path, 202, payload)
    assert accepted["kind"] == f"schedule.{verb}"
    stop = time.monotonic() + 40
    while time.monotonic() < stop:
        operation = request("GET", f"/operations/{accepted['id']}", 200)
        if operation["status"] in ("failed", "cancelled", "interrupted"):
            raise RuntimeError(f"{verb} ended {operation['status']} ({operation.get('error_code')})")
        if operation["status"] == "succeeded":
            assert operation["result"] == {"ready": True}
            state = json.loads(db.execute("SELECT state FROM operations WHERE id=?", [operation["id"]]).fetchone()[0])
            assert state["engine"]["owner"] == "rust"
            steps = db.execute("SELECT action,status FROM operation_engine_steps WHERE operation_id=? ORDER BY id", [operation["id"]]).fetchall()
            assert steps[0] == ("incus.instance.read", "done") and all(row[1] == "done" for row in steps)
            return [row[0] for row in steps]
        time.sleep(.25)
    raise RuntimeError(f"{verb} did not settle")


def power(verb, *, evidence=False):
    accepted = request("POST", f"/instances/{instance}/{verb}", 202)
    assert accepted["kind"] == f"instance.{verb}"
    stop = time.monotonic() + 85
    while time.monotonic() < stop:
        operation = request("GET", f"/operations/{accepted['id']}", 200)
        if operation["status"] in ("failed", "cancelled", "interrupted"):
            failure = db.execute("SELECT name,error_code FROM operation_engine_steps WHERE operation_id=? AND status='failed'", [accepted["id"]]).fetchall()
            raise RuntimeError(f"{verb} ended {operation['status']} ({operation.get('error_code')}, {failure})")
        if operation["status"] == "succeeded":
            intent = json.loads(db.execute("SELECT input FROM operations WHERE id=?", [accepted["id"]]).fetchone()[0])
            assert intent["signed_power"] is True and intent["container_schedule_power"] is True
            rows = db.execute("SELECT name,status FROM operation_engine_steps WHERE operation_id=? AND status <> 'pending' ORDER BY id", [accepted["id"]]).fetchall()
            assert all(row[1] == "done" for row in rows)
            steps = [row[0] for row in rows]
            return (operation, steps) if evidence else steps
        time.sleep(.25)
    raise RuntimeError(f"{verb} did not settle")


def power_state():
    return json.loads(subprocess.check_output(
        ["incus", "query", f"/1.0/instances/instance-{instance}/state?project=orbit-instances"],
        text=True, timeout=10,
    ))["status"]


def journal_count(prefix):
    return guest("journalctl", "--quiet", "--output=cat", f"SYSLOG_IDENTIFIER={prefix}").splitlines().count("schedule-proof")


def main():
    guest("install", "-d", "-m", "0770", "-o", "www-data", "-g", "www-data", "/srv/workspace")
    guest("install", "-d", "/etc/orbit")
    guest("/bin/sh", "-ec", "cat > /srv/workspace/.env", input_text="SCHEDULE_PROOF=workspace-env\n")
    guest("/bin/sh", "-ec", "cat > /srv/workspace/work; chmod 755 /srv/workspace/work",
          input_text='#!/bin/sh\ntest "$(id -un)" = www-data && test "$SCHEDULE_PROOF" = workspace-env && echo schedule-proof\n')
    observed = {"create": apply("POST", "/schedules", "create", {
        "target_type": "instance", "target_id": instance, "name": "container-schedule-proof",
        "calendar": "*-*-* *:*:00", "command": "/srv/workspace/work", "timeout_seconds": 300, "start": False,
    })}
    row = db.execute("SELECT id,trigger,swamp_workflow_id FROM schedules WHERE target_id=?", [instance]).fetchone()
    schedule, trigger, workflow = row
    assert (trigger, workflow) == ("container", None)
    prefix = f"orbit-schedule-{schedule}"
    path = f"/schedules/{schedule}"
    timer = guest("cat", f"/etc/systemd/system/{prefix}.timer")
    service = guest("cat", f"/etc/systemd/system/{prefix}.service")
    for line in ("Persistent=false", "DeferReactivation=true"):
        assert line in timer.splitlines()
    for line in ("User=www-data", "Group=www-data", "EnvironmentFile=-/srv/workspace/.env", "TimeoutStartSec=300"):
        assert line in service.splitlines()
    observed["enable"] = apply("POST", path + "/activate", "enable")
    assert guest("systemctl", "is-active", prefix + ".timer").strip() == "active"
    handover = subprocess.run(
        ["php", "-r", """
        require 'vendor/autoload.php';
        $app = require 'bootstrap/app.php';
        $app->make(Illuminate\\Contracts\\Console\\Kernel::class)->bootstrap();
        $instance = App\\Models\\Instance::query()->findOrFail((int) $argv[1]);
        $plan = app(App\\Domain\\Instances\\Deployment\\ProductionContainerUnits::class)->forInstance($instance);
        exit(in_array($argv[2], $plan['timers'], true) ? 0 : 1);
        """, str(instance), prefix + ".timer"],
        cwd=base / "stock/apps/gateway", env={**os.environ, "APP_ENV": "testing", "DB_CONNECTION": "sqlite",
            "DB_DATABASE": str(base / "gateway.sqlite"), "ORBIT_HOME": str(base / "home")},
        capture_output=True, timeout=10,
    )
    if handover.returncode:
        raise RuntimeError("release handover did not discover the enabled timer")
    observed["disable"] = apply("POST", path + "/disable", "disable")
    state = guest("systemctl", "show", prefix + ".timer", "--property=ActiveState", "--value").strip()
    assert state == "inactive"
    if sys.argv[3:] == ["container-disable"]:
        expected = "/api/v1" + path + "/disable"
        trace = (base / "rust-family.log").read_text().splitlines()
        assert any(
            row[0] == "POST" and row[1] == "/api/v1/schedules" and row[3] == 202
            for line in trace if line.startswith("family-ingress ")
            for row in [json.loads(line.removeprefix("family-ingress "))]
        )
        assert any(
            row[0] == "POST" and row[1] == expected and row[3] == 202
            for line in trace if line.startswith("family-ingress ")
            for row in [json.loads(line.removeprefix("family-ingress "))]
        )
        desired = db.execute("SELECT desired_timer_state FROM schedules WHERE id=?", [schedule]).fetchone()
        assert desired == ("disabled",)
        (base / "container-disable-evidence.json").write_text(json.dumps({
            "signed_controls": observed,
            "create_listener": "rust",
            "disable_listener": "rust",
            "timer_active_state": state,
            "desired_timer_state": desired[0],
        }))
        print("container_controls_verified")
        return
    observed["run"] = apply("POST", path + "/run", "run")
    for _ in range(25):
        if "schedule-proof" in guest("journalctl", "--quiet", "--output=cat", f"SYSLOG_IDENTIFIER={prefix}").splitlines():
            break
        time.sleep(.25)
    else:
        raise RuntimeError("expected attributed service output")
    apply("POST", "/schedules", "create", {
        "target_type": "instance", "target_id": instance, "name": "disabled-fixture",
        "calendar": "*-*-* *:*:00", "command": "/srv/workspace/work", "timeout_seconds": 300, "start": False,
    })
    disabled_uuid = db.execute("SELECT id FROM schedules WHERE name='disabled-fixture'").fetchone()[0]
    # Enter the freeze with ample time before the next per-minute slot.
    if time.time() % 60 > 35:
        time.sleep(61 - time.time() % 60)
    apply("POST", path + "/activate", "enable")
    assert guest("systemctl", "is-active", prefix + ".timer").strip() == "active"
    before = journal_count(prefix)
    sleep_steps = power("sleep")
    assert sleep_steps[-1] == "power-transition"
    if power_state() != "Frozen":
        raise RuntimeError(f"expected a frozen guest, observed {power_state()}")
    request("POST", path + "/run", 409, error_code="schedule.target_inactive")
    assert power_state() == "Frozen"
    time.sleep(63 - time.time() % 60)
    wake_steps = power("wake")
    assert wake_steps[0] == "power-transition" and len(wake_steps) == 2
    assert power_state() == "Running"
    assert guest("systemctl", "is-active", prefix + ".timer").strip() == "active"
    assert guest("systemctl", "show", f"orbit-schedule-{disabled_uuid}.timer", "--property=ActiveState", "--value").strip() == "inactive"
    time.sleep(3)
    assert journal_count(prefix) == before
    # Remove the enabled unit on a second disposable freeze to force a real Node rejection.
    power("sleep")
    assert power_state() == "Frozen"
    subprocess.run(["incus", "--project", "orbit-instances", "file", "delete",
                    f"instance-{instance}/etc/systemd/system/{prefix}.timer"],
                   capture_output=True, timeout=15, check=True)
    failed = request("POST", f"/instances/{instance}/wake", 202)
    deadline = time.monotonic() + 85
    while time.monotonic() < deadline:
        outcome = request("GET", f"/operations/{failed['id']}", 200)
        if outcome["status"] in ("failed", "cancelled", "interrupted", "succeeded"):
            break
        time.sleep(.25)
    assert outcome["status"] == "failed" and outcome["error_code"] == "schedule.activation_failed"
    assert db.execute("SELECT lock_key FROM operations WHERE id=?", [failed["id"]]).fetchone() == (None,)
    assert db.execute("""
        SELECT name, status FROM operation_engine_steps WHERE operation_id=? ORDER BY id
    """, [failed["id"]]).fetchall() == [("power-transition", "done"), ("timer-1" if disabled_uuid < schedule else "timer-0", "failed")]
    assert power_state() == "Running"
    apply("DELETE", f"/schedules/{disabled_uuid}", "destroy")
    observed["destroy"] = apply("DELETE", path, "destroy")
    assert db.execute("SELECT COUNT(*) FROM schedules WHERE id=?", [schedule]).fetchone() == (0,)
    guest("/bin/sh", "-ec", 'test -z "$(find /etc/systemd/system -name "$1*")"; test ! -f "/etc/orbit/schedules/$2.sh"', "_", prefix, schedule)
    (base / "container-schedule-evidence.json").write_text(json.dumps({
        "signed_controls": observed, "sleep_steps": sleep_steps, "wake_steps": wake_steps,
        "activation_failure": {"error_code": outcome["error_code"], "lock_released": True},
        "no_catchup": True, "frozen_run_refused": True, "disabled_stayed_inactive": True, "workspace_environment": True, "service_account": "www-data",
        "persistent": False, "defer_reactivation": True, "handover_timer_discovered": True, "units_removed": True,
    }))
    print("container_controls_verified")


def on_guest(script, *args, input_text=None):
    return guest("/bin/sh", "-ec", script, "fixture", *args, input_text=input_text)


def timer_state(schedule):
    return guest("systemctl", "show", f"orbit-schedule-{schedule}.timer", "-p", "ActiveState", "--value").strip()


def sleep_to_disk():
    # Keep >32 MiB resident even after reclaim. Each process stays under its own memlock limit.
    source = """
import ctypes
import mmap
import os
import time

for _ in range(12):
    if os.fork() == 0:
        size = 4 << 20
        memory = mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
        addr = ctypes.addressof(ctypes.c_char.from_buffer(memory))
        assert ctypes.CDLL(None).mlock(ctypes.c_void_p(addr), ctypes.c_size_t(size)) == 0
        open(f"/run/schedule-pressure/{os.getpid()}", "x").close()
        time.sleep(120)
        os._exit(0)
while True:
    os.wait()
"""
    guest("mkdir", "/run/schedule-pressure")
    on_guest('cat > /run/schedule-pressure.py', input_text=source)
    guest("systemd-run", "--quiet", "--unit=schedule-fixture-pressure", "--property=LimitMEMLOCK=8M",
          "/usr/bin/python3", "/run/schedule-pressure.py")
    for _ in range(20):
        if len(guest("ls", "/run/schedule-pressure").splitlines()) == 12:
            break
        time.sleep(.25)
    else:
        raise RuntimeError("could not establish resident memory pressure in guest")
    operation, steps = power("sleep", evidence=True)
    assert power_state() == "Stopped" and operation["result"]["sleep"] == "stopped"
    assert len(steps) == 5 and steps[-1] == "power-transition"
    return {"id": operation["id"], "status": operation["status"], "outcome": operation["result"]["sleep"], "steps": steps}


def swamp_history(action, run):
    native = base / "native"
    command = ["runuser", "-u", "orbit", "--", "env", f"HOME={native}", f"SWAMP_HOME={native}/swamp-home",
               f"SWAMP_CONFIG_DIR={native}/config", f"SWAMP_API_KEY_FILE={native}/api-key",
               "SWAMP_NO_TELEMETRY=1", "SWAMP_NO_UPDATE_CHECK=1", "SWAMP_NO_INBOX_NOTICE=1",
               f"{native}/bin/swamp", "workflow", "history", action, run, "--repo-dir", f"{native}/repo", "--json"]
    return json.loads(subprocess.run(command, cwd=native, capture_output=True, text=True, timeout=15, check=True).stdout)


def native_history(run, workflow, required):
    history = swamp_history("get", run)
    assert (history["workflowName"], history["status"]) == (workflow, "succeeded")
    steps = [
        {"job": job["name"], "step": step["name"], "status": step["status"],
         "started_at": step.get("startedAt"), "completed_at": step.get("completedAt")}
        for job in history["jobs"] for step in job["steps"] if step["status"] == "succeeded"
    ]
    for name in required:
        assert any(step["step"] == name or step["step"].startswith(name + "-") for step in steps), name
    assert not Path(f"/tmp/orbit-ansible-{run}").exists()
    return {"run_id": run, "workflow": workflow, "status": history["status"], "steps": steps}


def native_failure(run):
    history = swamp_history("get", run)
    steps = [step for job in history["jobs"] for step in job["steps"]]
    for step in steps:
        if step["name"] in ("result", "Read the container result") and step["status"] == "succeeded":
            phase = json.loads(step["outputs"]["stdout"])
            code = phase.get("error_code", "")
            if re.fullmatch(r"[a-z]+\.[a-z_]+", code):
                print(f"Observer native result code {code}", file=sys.stderr)
    logs = json.dumps(swamp_history("logs", run), indent=2)
    for line in logs.splitlines():
        if re.search(r"\[ERROR\]|fatal:|UNREACHABLE|failed: \[|No such file or directory|ModuleNotFoundError|Permission denied", line, re.I) and not re.search(r"password|token|secret|signature|authorization|BEGIN", line, re.I):
            message = re.sub(r"[A-Za-z0-9_+=/.-]{36,}", "[redacted]", line)
            print("Observer native diagnostic", message[:350], file=sys.stderr)
    return [step["name"] for step in steps if step["status"] == "failed"]


def fixture_messages(log):
    with (base / log).open() as stream:
        for line in stream:
            if line.startswith("{") and line.endswith("\n"):
                yield json.loads(line)


def continuation_wire(operation_id):
    read_step = f"{operation_id}:check-running"
    timer_step = f"{operation_id}:timer-0"
    deadline = time.monotonic() + 4
    while time.monotonic() < deadline:
        read = next((message for message in fixture_messages("native-reads.log") if message["operation"] == read_step), None)
        order = receipt = None
        for message in fixture_messages("bus-tap.log"):
            body = message.get("body")
            if not isinstance(body, dict):
                continue
            if message["subject"] == "orbit.node.2.orders" and body.get("payload", {}).get("operation") == timer_step:
                order = body["payload"]
            if message["subject"] == "orbit.receipts.2" and body.get("line", {}).get("operation") == timer_step:
                if body["line"]["status"] == "applied":
                    receipt = body["line"]
        if read is not None and order is not None and receipt is not None:
            return read, order, receipt
        time.sleep(.1)
    raise RuntimeError(f"missing continuation wire for operation {operation_id}")


def verify_native_boot(verb, enabled, disabled, required, payload=None):
    accepted = request("POST", f"/instances/{instance}/{verb}", 202, payload)
    operation_id = accepted["id"]
    assert accepted["kind"] == f"instance.{verb}"
    deadline = time.monotonic() + 235
    while time.monotonic() < deadline:
        row = db.execute("SELECT status,state,lock_key,error_code,result FROM operations WHERE id=?", [operation_id]).fetchone()
        if row[0] in ("succeeded", "failed", "cancelled", "interrupted"):
            break
        time.sleep(.25)
    state = json.loads(row[1])
    if row[0] != "succeeded":
        progress = state.get("native_progress", {})
        failed = [name for name, step in progress.get("steps", {}).items() if step.get("status") == "failed"]
        run = state.get("swamp_run_id", "unbound")
        if re.fullmatch(r"[a-f0-9-]{36}", run):
            try:
                failed = native_failure(run)
            except (subprocess.SubprocessError, ValueError, KeyError):
                pass
        raise RuntimeError(f"{verb} operation {operation_id} ended {row[0]} ({row[3]}, run {run}, failed steps {failed})")
    assert row[2:4] == (None, None)
    result = json.loads(row[4])
    assert state["container_schedule_rearm"] == result
    run = str(uuid.UUID(state["container_schedule_native_run"]))
    assert state["swamp_run_id"] == f"engine-{operation_id}"
    engine = state["engine"]
    assert engine["owner"] == "rust" and engine["receipt_outcome"]["status"] == "succeeded"
    plan = engine["receipt_plan"]
    assert plan["kind"] == accepted["kind"] and plan["fence"] == f"instance:{instance}"
    rows = db.execute("""
        SELECT name,action,status,first_sent_ms,done_ms,output,sends FROM operation_engine_steps
        WHERE operation_id=? ORDER BY id
    """, [operation_id]).fetchall()
    assert [row[:3] for row in rows] == [("check-running", "incus.instance.read", "done"),
                                        ("timer-0", "systemd.unit.ensure", "done")]
    check, ensure = rows
    assert engine["started_ms"] <= check[3] <= check[4] <= ensure[3] <= ensure[4] <= engine["finished_ms"]
    assert check[6] > 0 and ensure[6] > 0
    # The engine clears the admitted step inputs at settlement. Observe the actual read reply and mutation wire.
    read, order, receipt = continuation_wire(operation_id)
    assert (read["action"], read["status"], read["state"], read["power_state"]) == (check[1], "output", "present", "Running")
    assert order["action"] == ensure[1]
    assert (order["input"]["unit"], order["input"]["enabled"], order["input"]["state"]) == (f"orbit-schedule-{enabled}.timer", True, "running")
    assert receipt["action"] == ensure[1] and receipt["changes"] == int(ensure[5])
    assert power_state() == "Running"
    assert db.execute("SELECT power_state FROM instance_runtimes WHERE instance_id=?", [instance]).fetchone() == ("running",)
    timers = {"enabled": timer_state(enabled), "disabled": timer_state(disabled)}
    assert timers == {"enabled": "active", "disabled": "inactive"}
    workflow = "operation-instance-wake" if verb == "wake" else "operation-instance-deploy-direct"
    return {"operation_id": operation_id, "operation_kind": accepted["kind"], "status": row[0],
            "fence_released": row[2] is None, "power_state": power_state(), "timer_states": timers,
            "native": native_history(run, workflow, required),
            "rust_receipts": [{"step": name, "action": action, "status": status, "sent_ms": sent, "done_ms": done,
                               **({"receipt": read} if name == "check-running" else
                                  {"unit": order["input"]["unit"], "receipt": {"status": receipt["status"], "changes": receipt["changes"]}}), "sends": sends}
                              for name, action, status, sent, done, output, sends in rows]}, result


def native_main():
    native = base / "native"
    guest("install", "-d", "-m", "0770", "-o", "agent", "-g", "www-data", "/srv/workspace")
    bundle = (native / "base.bundle").read_bytes()
    subprocess.run(["incus", "--project", "orbit-instances", "file", "push", "-", f"instance-{instance}/var/tmp/source.bundle"],
                   input=bundle, capture_output=True, timeout=15, check=True)
    on_guest('chown agent /var/tmp/source.bundle; runuser -u agent -- git clone -q --branch main /var/tmp/source.bundle /srv/workspace; rm /var/tmp/source.bundle')
    git = ("runuser", "-u", "agent", "--", "git", "-C", "/srv/workspace")
    assert guest(*git, "rev-parse", "HEAD").strip() == (native / "base-commit").read_text().strip()
    guest("install", "-d", "/etc/orbit")
    guest("install", "-o", "www-data", "-m", "0600", "/dev/null", "/var/lib/schedule-proof-fires")
    # One forthcoming calendar slot, with the following slot an hour later.
    missed = int(time.time()) + 35
    calendar = datetime.fromtimestamp(missed, timezone.utc).strftime("*-*-* *:%M:%S UTC")
    for name in ("enabled-proof", "disabled-proof"):
        apply("POST", "/schedules", "create", {"target_type": "instance", "target_id": instance,
              "name": name, "calendar": calendar, "command": "/srv/workspace/schedule-proof", "timeout_seconds": 300, "start": False})
    schedules = dict(db.execute("SELECT name,id FROM schedules WHERE target_id=?", [instance]).fetchall())
    enabled, disabled = schedules["enabled-proof"], schedules["disabled-proof"]
    apply("POST", f"/schedules/{enabled}/activate", "enable")
    assert (timer_state(enabled), timer_state(disabled)) == ("active", "inactive")
    assert guest("cat", "/var/lib/schedule-proof-fires") == ""
    sleep = sleep_to_disk()
    assert time.time() < missed
    time.sleep(missed + 2 - time.time())
    wake, result = verify_native_boot("wake", enabled, disabled, ("Wake the container", "result", "cleanup"))
    assert result["wake"] == "started"
    time.sleep(2)
    fires = guest("cat", "/var/lib/schedule-proof-fires").splitlines()
    assert fires == []
    wake.update({"sleep": sleep, "wake": result["wake"], "elapsed_calendar_slot": missed, "catchup_invocations": len(fires)})
    print(f"Observer verified B1 native run {wake['native']['run_id']}", file=sys.stderr)

    sleep = sleep_to_disk()
    commit = (native / "deploy-commit").read_text().strip()
    deploy, result = verify_native_boot("deploy", enabled, disabled,
        ("Start the container", "Prepare the container", "Run dev deploy steps", "Read the container result"), payload={})
    assert result["commit"] == commit
    assert guest(*git, "rev-parse", "HEAD").strip() == commit
    assert guest("cat", "/home/agent/.schedule-deploy-proof").strip() == commit
    deployment_id = result["deployment_id"]
    history = db.execute('SELECT status,"commit",events,finished_at FROM instance_deployments WHERE id=? AND instance_id=?',
                         [deployment_id, instance]).fetchone()
    assert history[0:2] == ("succeeded", commit) and history[3] is not None
    events = [event for event in json.loads(history[2]) if event["type"] == "phase"]
    assert any(event.get("step_name") == "record-checkout" and event.get("status") == "succeeded" for event in events)
    deploy.update({"sleep": sleep, "checkout_commit": commit, "deploy_step_commit": commit,
                   "history": {"id": deployment_id, "status": history[0], "commit": history[1], "events": events}})
    (base / "container-native-evidence.json").write_text(json.dumps({"B1": wake, "B2": deploy}))
    print("container_controls_verified")


try:
    native_main() if sys.argv[3:] == ["container-native"] else main()
except (AssertionError, subprocess.SubprocessError, RuntimeError, TypeError, KeyError, StopIteration, sqlite3.Error) as error:
    line = next(frame.lineno for frame in reversed(traceback.extract_tb(error.__traceback__)) if frame.filename == __file__)
    detail = str(error) if isinstance(error, RuntimeError) else ""
    if isinstance(error, KeyError) and re.fullmatch(r"[a-z_]+", str(error.args[0])):
        detail = f"missing field {error.args[0]}"
    if isinstance(error, subprocess.CalledProcessError):
        stderr = error.stderr or ""
        if isinstance(stderr, bytes):
            stderr = stderr.decode(errors="replace")
        indicators = re.findall(r"invalid user|unknown user|invalid group|Permission denied|not found|No such file or directory|"
                                r"does not exist|not a git repository|already exists|unknown option|not a valid bundle|"
                                r"Operation not permitted|not running|Resource temporarily unavailable", stderr, re.I)
        detail = f"exit {error.returncode}, indicators {sorted(set(indicators))}"
    print("Observer", type(error).__name__, "at line", line, detail, file=sys.stderr)
    raise SystemExit(1)
