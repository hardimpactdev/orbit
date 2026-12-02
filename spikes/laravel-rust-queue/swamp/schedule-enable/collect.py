"""Correlate independent systemd state with the signed order, receipt and public result."""
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request

d, phase = Path(sys.argv[1]), sys.argv[2]


def read(name):
    return json.loads((d / f"{name}.json").read_text())


def lines(name, prefix="{"):
    return [json.loads(line if prefix == "{" else line[len(prefix):])
            for line in (d / name).read_text().splitlines() if line.startswith(prefix)]


def properties(name):
    return dict(line.split("=", 1) for line in (d / name).read_text().splitlines())


def epoch(value):
    return int(subprocess.check_output(["date", "-u", "-d", value, "+%s"], text=True).strip())


fixture = read("fixture")


def observe(when):
    for role in ("schedule", "sibling"):
        timer = properties(f"{when}-{role}.timer")
        service = properties(f"{when}-{role}.service")
        unit = f'orbit-schedule-{fixture[role]}'
        assert timer["LoadState"] == service["LoadState"] == "loaded", (timer, service)
        assert timer["Triggers"] == f"{unit}.service", timer
        assert timer["LastTriggerUSec"] in ("", "n/a"), timer
        assert service["ActiveState"] == "inactive" and not service["InvocationID"].strip("0"), service
        assert service["ExecMainStartTimestampMonotonic"] == service["InactiveExitTimestampMonotonic"] == "0", service
        jobs = (d / f"{when}-jobs").read_text()
        assert unit not in jobs, jobs
        stamp = (d / f"{when}-{role}.stamp").read_text().strip()
        if when == "after" and role == "schedule":
            assert timer["UnitFileState"] == "enabled" and timer["ActiveState"] == "active", timer
            assert epoch(timer["NextElapseUSecRealtime"]) == fixture["first_fire_epoch"], timer
            if stamp != "absent":
                assert int(stamp) < fixture["first_fire_epoch"], stamp
        else:
            assert timer["UnitFileState"] == "disabled" and timer["ActiveState"] == "inactive" and stamp == "absent", (timer, stamp)
    calendar = (d / f"{when}-calendar").read_text()
    assert "Next elapse:" in calendar and "Iteration #2:" not in calendar, calendar
    assert fixture["first_fire_epoch"] - time.time() > 86400
    if when == "after":
        for suffix in ("timer", "service", "stamp"):
            assert (d / f"after-sibling.{suffix}").read_text() == (d / f"before-sibling.{suffix}").read_text(), suffix
    print(json.dumps({"phase": when, "no_fire": True, "sibling_unchanged": when == "after"}))


if phase in ("before", "after"):
    observe(phase)
    sys.exit()

leg = phase
accepted = read("accepted")
op_id = accepted["envelope"]["data"]["id"]
key = f"{op_id}:timer"
path = f'/api/v1/schedules/{fixture["schedule"]}'
target = f'2:schedule-{fixture["schedule"]}'
record = {"accepted": accepted, "fixture": fixture, "leg": leg}
out = d / "comparison.json"


def save():
    out.write_text(json.dumps(record, indent=2) + "\n")


with sqlite3.connect(d / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    operation = dict(db.execute("""select id,kind,target_type,target_id,node_id,request_id,status,triggered_by,input,state,
                                    lock_key,idempotency_key,started_at,dispatched_at,finished_at from operations where id=?""",
                                (op_id,)).fetchone())
    steps = [dict(row) for row in db.execute("""select operation_id,name,node_id,action,target,success,status,sends,
        budget_ms,resend_ms,first_sent_ms,first_order_expires_ms,resend_at_ms,done_ms,late,output
        from operation_engine_steps where operation_id=?""", (op_id,))]
    runs = db.execute("select count(*) from operations where kind='schedule.run'").fetchone()[0]
    activity = [dict(row) for row in db.execute("select request_id,command,caller_node_id,target_node_id,status "
        "from activity_log where request_id=?", (operation["request_id"],))]
operation["state"] = json.loads(operation["state"])
operation["input"] = json.loads(operation["input"])
record.update(operation=operation, steps=steps, schedule_runs=runs, activity=activity)
save()

timeout = time.monotonic() + 40
while True:
    seen = lines("delivery.log")
    engine = [e for e in seen if e["sid"] == 1 and e["body"].get("operation") == op_id]
    receipts = [e for e in seen if e["sid"] == 2 and e["body"].get("line", {}).get("operation") == key]
    orders = [e for e in seen if e["sid"] == 3 and e["body"].get("operation") == key]
    starts = [e for e in engine if e["subject"] == "orbit.engine.start"]
    deadlines = [e for e in engine if e["subject"] == "orbit.engine.deadline"]
    durables = {}
    if deadlines:
        try:
            url = "http://127.0.0.1:18222/jsz?accounts=true&streams=true&consumers=true"
            with urllib.request.urlopen(url, timeout=5) as response:
                info = json.load(response)
            durables = {c["name"]: {k: c[k] for k in ("num_redelivered", "num_ack_pending", "ack_floor", "delivered")}
                        for a in info["account_details"] for s in a["stream_detail"] for c in s.get("consumer_detail", [])
                        if c["name"] in ("gateway-engine", "gateway-receipts", "node-2")}
        except (TimeoutError, urllib.error.URLError):
            pass
        if len(durables) == 3 and all(c["num_ack_pending"] == 0 for c in durables.values()):
            break
    if time.monotonic() >= timeout:
        break
    time.sleep(.2)

tap = [e for e in lines("tap.log") if e["body"] and (e["body"].get("operation") == op_id
       or e["body"].get("payload", {}).get("operation") == key or e["body"].get("line", {}).get("operation") == key)]
journal = [e for e in lines("executor-journal.jsonl") if e.get("operation") == key]
deliveries = [*engine, *receipts]
duplicates = [e for e in deliveries if e["ack"].split(".")[-5] != "1"]
record.update(orders=orders, receipts=receipts, starts=starts, deadlines=deadlines, duplicates=duplicates,
              tap=tap, journal=journal, durables=durables)
save()

assert len(orders) == len(receipts) == len(starts) == len(deadlines) == len(steps) == 1, (orders, receipts, engine, steps)
assert not duplicates and len(durables) == 3 and all(c["num_redelivered"] == c["num_ack_pending"] == 0 for c in durables.values()), durables
assert {e["subject"] for e in tap if e["via"] == "jetstream"} == {"orbit.engine.start", "orbit.engine.deadline"}, tap
order, line, step = orders[0]["body"], receipts[0]["body"]["line"], steps[0]
assert [seen.index(e) for e in (starts[0], orders[0], receipts[0], deadlines[0])] == sorted(
    seen.index(e) for e in (starts[0], orders[0], receipts[0], deadlines[0])), seen
assert order["operation"] == line["operation"] == key
assert orders[0]["signature_verified"] and orders[0]["subject"] == "orbit.node.2.orders" and str(order["node"]) == "2"
assert receipts[0]["subject"] == "orbit.receipts.2" and str(receipts[0]["body"]["node"]) == "2"
assert f'Nats-Msg-Id: {order["nonce"]}' in receipts[0]["headers"]
action = "systemd.unit.ensure"
assert step["name"] == "timer" and step["node_id"] == 2 and step["success"] == "output" and step["status"] == "done", step
assert step["target"] == order["target"] == line["target"] == target
assert step["action"] == order["action"] == line["action"] == action
assert (step["sends"], step["budget_ms"], step["resend_ms"], step["late"]) == (1, 60000, 10000, 0), step
assert step["first_sent_ms"] <= step["done_ms"] and step["first_order_expires_ms"] == order["expires_ms"], step
assert f"Nats-Scheduler: orbit.engine.schedule.{op_id}.timer.1" in deadlines[0]["headers"]
assert order["input"] == {"unit": f'orbit-schedule-{fixture["schedule"]}.timer', "enabled": True, "state": "running",
                          "budget_ms": 20000, "strict": True, "report": True}, order
assert line["status"] == "output" and line["repeat"] is False and step["output"] == line["stdout"], line
receipt = json.loads(line["stdout"])
assert receipt == {"load_state": "loaded", "unit_file_state": "enabled", "active_state": "active", "changes": 2,
                   "next_elapse": receipt["next_elapse"]}, receipt
assert epoch(receipt["next_elapse"]) == epoch(properties("after-schedule.timer")["NextElapseUSecRealtime"]) == fixture["first_fire_epoch"]
assert [e["record"] for e in journal] == ["seen", "open", "done"], journal
assert all(e["nonce"] == order["nonce"] and e["action"] == action and e["target"] == target for e in journal), journal
assert journal[1]["input"] == order["input"] and journal[-1]["outcome"] == {"status": "output", "stdout": line["stdout"]}, journal

assert operation["request_id"] == accepted["envelope"]["meta"]["request_id"] and operation["idempotency_key"] == d.name
assert operation["state"]["swamp_run_id"] == f"engine-{op_id}" and operation["lock_key"] is None
assert operation["state"]["engine"].get("owner") == ("rust" if leg == "rust" else None), operation
assert operation["status"] == "succeeded" and operation["triggered_by"] == "operator"
intent = operation["input"]
assert set(intent) == {"id", "node_id", "caller_node_id", "created", "user", "group", "home", "working_directory", "shell",
                       "login_shell", "command", "calendar", "timeout_seconds", "desired", "command_hash"}, intent
assert intent["id"] == fixture["schedule"] and intent["node_id"] == 2 and intent["caller_node_id"] == 1, intent
assert intent["working_directory"] == fixture["checkout"] and intent["command"] == {"$secret": "schedule.command", "id": 1}
assert len(intent["command_hash"]) == 64 and intent["calendar"] == fixture["calendar"] and intent["desired"] == "disabled"
assert runs == 0 and len(activity) == 1 and activity[0]["caller_node_id"] == 1, (runs, activity)
polls = read("polls")
caddy = [e for e in lines("routing/caddy-access.jsonl") if e["request"]["uri"].startswith("/api/v1/")]
expected = [("GET", path, 200), ("POST", path + "/activate", 202)]
expected += [("GET", f"/api/v1/operations/{op_id}", 200)] * len(polls)
expected += [("GET", path, 200)]
assert [(e["request"]["method"], e["request"]["uri"], e["status"]) for e in caddy] == expected, caddy
assert all(e["request"]["remote_ip"] == "10.231.0.1" for e in caddy), caddy
record.update(public_requests=expected, admission_ms=accepted["admission_ms"], first_terminal_ms=polls[-1]["elapsed_ms"])
if leg == "rust":
    ingress = lines("server.log", "family-ingress ")
    worker = lines("worker.log", "engine-delivery ")
    record.update(private_ingress=ingress, private_deliveries=worker)
    save()
    assert ingress == [["POST", path + "/activate", "10.231.0.1", 202]], ingress
    assert sorted(worker) == sorted([["orbit.engine.start", op_id, 204], ["receipt", 2, key, 204],
                                     ["orbit.engine.deadline", op_id, 204]]), worker
save()
print(json.dumps({"worker_owner": leg, "operation": op_id, "signed_orders": len(orders), "output_receipts": len(receipts),
                  "changes": receipt["changes"], "starts": len(starts), "deadlines": len(deadlines),
                  "duplicate_deliveries": len(duplicates), "schedule_runs": runs, "fence_released": True}))
