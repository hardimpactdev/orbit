"""Correlate the ordered host journal, authenticated bus, public PHP and independent SSH."""
import json
from pathlib import Path
import sqlite3
import sys
import time
import urllib.error
import urllib.request

d, leg = Path(sys.argv[1]), sys.argv[2]
comparison = d / "comparison.json"


def read(name):
    return json.loads((d / f"{name}.json").read_text())


def lines(name):
    return [json.loads(line) for line in (d / name).read_text().splitlines() if line.startswith("{")]


def save(value):
    comparison.write_text(json.dumps(value, indent=2) + "\n")


def consumer_state():
    url = "http://127.0.0.1:18222/jsz?accounts=true&streams=true&consumers=true"
    with urllib.request.urlopen(url, timeout=8) as response:
        info = json.load(response)
    return {
        c["name"]: {k: c[k] for k in ("num_redelivered", "num_ack_pending", "ack_floor", "delivered")}
        for account in info["account_details"] for stream in account["stream_detail"]
        for c in stream.get("consumer_detail", []) if c["name"] in ("gateway-engine", "gateway-receipts", "node-2")
    }


def ssh_properties(name):
    return dict(line.split("=", 1) for line in (d / name).read_text().splitlines())


accepted = read("accepted")["envelope"]
op_id = accepted["data"]["id"]
names = ("read", "restart")
keys = [f"{op_id}:{name}" for name in names]
fields = """id, operation_id, name, node_id, action, target, status, sends, budget_ms, resend_ms,
            first_sent_ms, first_order_expires_ms, resend_at_ms, done_ms, late, output"""
with sqlite3.connect(d / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    operation = dict(db.execute("""SELECT id,kind,target_type,target_id,node_id,request_id,status,triggered_by,input,state,
                                   started_at,dispatched_at,finished_at FROM operations WHERE id=?""", (op_id,)).fetchone())
    steps = [dict(row) for row in db.execute(f"SELECT {fields} FROM operation_engine_steps WHERE operation_id=? ORDER BY id", (op_id,))]
    fence_count = db.execute("SELECT COUNT(*) FROM operations WHERE lock_key = 'process:1'").fetchone()[0]
operation["state"] = json.loads(operation["state"])
operation["input"] = json.loads(operation["input"])
before, after = ssh_properties("ssh-before"), ssh_properties("ssh-after")
record = {"operation": operation, "steps": steps, "fences": fence_count, "ssh_before": before, "ssh_after": after}
save(record)

# Observe both scheduled deadlines after the host steps have settled.
deadline = time.monotonic() + 60
durables = {}
monitor_failures = []
while True:
    seen = lines("delivery.log")
    engine = [e for e in seen if e["sid"] == 1 and e["body"].get("operation") == op_id]
    receipts = [e for e in seen if e["sid"] == 2 and e["body"].get("line", {}).get("operation") in keys]
    orders = [e for e in seen if e["sid"] == 3 and e["body"].get("operation") in keys]
    scheduled = [e for e in engine if e["subject"] == "orbit.engine.deadline"]
    if len(scheduled) >= 2:
        try:
            durables = consumer_state()
        except (TimeoutError, urllib.error.URLError) as exc:
            monitor_failures.append(type(exc).__name__)
        if durables and all(c["num_ack_pending"] == 0 for c in durables.values()):
            break
    if time.monotonic() >= deadline:
        break
    time.sleep(.2)

tap = [e for e in lines("tap.log")
       if e["body"] and (e["body"].get("operation") == op_id
       or e["body"].get("payload", {}).get("operation") in keys
       or e["body"].get("line", {}).get("operation") in keys)]
journal = [e for e in lines("executor-journal.jsonl") if e.get("operation") in keys]
start = [e for e in engine if e["subject"] == "orbit.engine.start"]
deliveries = [*engine, *receipts]
for event in deliveries:
    ack = event["ack"].split(".")
    event["delivery_number"] = int(ack[-5]) if len(ack) >= 9 and ack[:2] == ["$JS", "ACK"] else None
record.update(orders=orders, receipts=receipts, starts=start, deadlines=scheduled, tap=tap, journal=journal,
              durables=durables, monitor_failures=monitor_failures,
              duplicates=[e for e in deliveries if e["delivery_number"] != 1])
save(record)

assert operation["target_id"] == 1 and operation["node_id"] == 2 and operation["kind"] == "process.restart", operation
assert operation["request_id"] == accepted["meta"]["request_id"], "request id mismatch"
assert operation["input"]["caller_node_id"] == 1 and operation["input"]["on_demand"] is False, operation
assert operation["input"]["desired"] == "running" and operation["input"]["runtime"] == "systemd", operation
assert operation["state"]["swamp_run_id"] == f"engine-{op_id}", operation
assert operation["state"]["engine"].get("owner") == ("rust" if leg == "rust" else None), operation
assert operation["started_at"] and operation["dispatched_at"] and operation["finished_at"], operation
assert fence_count == 0, "Process fence remained after completion"
assert len(steps) == len(orders) == len(receipts) == len(scheduled) == 2 and len(start) == 1, {
    "steps": len(steps), "orders": len(orders), "receipts": len(receipts), "starts": len(start), "deadlines": len(scheduled),
}
for properties in (before, after):
    assert properties["LoadState"] == "loaded" and properties["ActiveState"] == "active", properties
    assert properties["UnitFileState"] == "enabled" and int(properties["MainPID"]) > 0, properties
old, replacement = before["InvocationID"], after["InvocationID"]
assert old and replacement and old != replacement, (before, after)
assert [event["body"]["operation"] for event in orders] == keys, orders
assert [event["body"]["line"]["operation"] for event in receipts] == keys, receipts
read_order, restart_order = orders
read_receipt, restart_receipt = receipts
assert [seen.index(event) for event in (start[0], read_order, read_receipt, restart_order, restart_receipt)] == sorted(
    seen.index(event) for event in (start[0], read_order, read_receipt, restart_order, restart_receipt)
), seen
assert [row["operation"] for row in journal] == [keys[0]] * 3 + [keys[1]] * 4, journal
unit = "orbit-process-1-chart-worker.service"
inputs = [
    {"unit": unit, "budget_ms": 20000, "replay": "first"},
    {"unit": unit, "budget_ms": 20000, "parity": True, "enabled": True, "expect_invocation": old,
     "call_ms": 60000, "polls": 30, "poll_ms": 1000},
]
outputs = [
    {"load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "invocation_id": old},
    {"invocation_id": replacement, "restarted": "now"},
]
for i, (name, action, budget) in enumerate(zip(names, ("systemd.unit.read", "systemd.unit.restart"), (60000, 120000))):
    step, sent, received = steps[i], orders[i], receipts[i]
    order, line = sent["body"], received["body"]["line"]
    assert step["name"] == name and step["status"] == "done" and step["sends"] == 1 and step["node_id"] == 2, step
    assert step["budget_ms"] == budget and step["resend_ms"] == 15000 and step["late"] == 0, step
    assert step["first_sent_ms"] <= step["done_ms"] and step["first_order_expires_ms"] == order["expires_ms"], step
    assert sent["signature_verified"] and sent["subject"] == "orbit.node.2.orders" and str(order["node"]) == "2", sent
    assert step["action"] == order["action"] == line["action"] == action, (step, order, line)
    assert step["target"] == order["target"] == line["target"] == "2:process-1", (step, order, line)
    assert order["input"] == inputs[i], order
    assert received["subject"] == "orbit.receipts.2" and str(received["body"]["node"]) == "2", received
    assert line["status"] == "output" and line["repeat"] is False and json.loads(line["stdout"]) == outputs[i], line
    assert step["output"] == line["stdout"], step
    records = [row for row in journal if row["operation"] == keys[i]]
    expected_records = ["seen", "open", "done"] if i == 0 else ["seen", "open", "note", "done"]
    assert [row["record"] for row in records] == expected_records, records
    assert all(row["nonce"] == order["nonce"] and row["action"] == action and row["target"] == order["target"]
               for row in records), records
    assert records[1]["input"] == order["input"] and records[-1]["outcome"] == {"status": "output", "stdout": line["stdout"]}, records
    assert all(row["expires_ms"] == order["expires_ms"] for row in records[:2]), records
    if i == 1:
        assert records[2]["note"] == {"unit": unit, "invocation_id": old}, records
    assert f'Nats-Msg-Id: {order["nonce"]}' in received["headers"], received
    event, = [e for e in scheduled if e["body"]["step"] == name]
    assert f"Nats-Scheduler: orbit.engine.schedule.{op_id}.{name}.1" in event["headers"], event
    assert event["at_ms"] >= step["resend_at_ms"] and event["at_ms"] >= restart_receipt["at_ms"], event

assert steps[0]["done_ms"] <= steps[1]["first_sent_ms"], steps
assert orders[0]["body"]["nonce"] != orders[1]["body"]["nonce"], orders
assert not record["duplicates"], deliveries
assert set(durables) == {"gateway-engine", "gateway-receipts", "node-2"}, durables
assert all(c["num_ack_pending"] == c["num_redelivered"] == 0 for c in durables.values()), durables
assert {e["subject"] for e in tap if e["via"] == "jetstream"} == {"orbit.engine.start", "orbit.engine.deadline"}, tap

access = (d / "routing/fpm-access.log").read_text().splitlines()
caddy = [event for event in lines("routing/caddy-access.jsonl") if event["request"]["uri"].startswith("/api/v1/")]
polls = read("polls")
terminal = polls[-1]["envelope"]["data"]
expected_http = [("POST", "/api/v1/processes/1/restart", 202)]
expected_http += [("GET", f"/api/v1/operations/{op_id}", 200)] * len(polls)
expected_http += [("GET", "/api/v1/processes?target_type=node&target_id=2", 200)]
assert [(e["request"]["method"], e["request"]["uri"], e["status"]) for e in caddy] == expected_http, caddy
assert all(e["request"]["remote_ip"] == "10.231.0.1" for e in caddy), caddy
post = [line for line in access if line.endswith("POST /index.php 202")]
assert len(post) == 1 and "/apps/gateway/public/index.php" in post[0], post
assert terminal["id"] == op_id and terminal["target_id"] == operation["target_id"] and terminal["kind"] == operation["kind"], terminal
assert terminal["status"] == operation["status"] == "succeeded", terminal
listed, = read("process-list")["selected"]
assert listed["status"] == "active" and listed["desired_state"] == "running", listed
record["ordinary_ingress"] = {"fpm_post": post[0], "requests": expected_http}
if leg == "rust":
    def traces(name, prefix):
        return [json.loads(row[len(prefix):]) for row in (d / name).read_text().splitlines() if row.startswith(prefix)]

    ingress = traces("server.log", "family-ingress ")
    worker = traces("worker.log", "engine-delivery ")
    record["rust_observation"] = {"ingress": ingress, "worker": worker}
    save(record)
    assert ingress == [["POST", "/api/v1/processes/1/restart", "10.231.0.1", 202]], ingress
    expected = [["orbit.engine.start", op_id, 204], *[["receipt", 2, key, 204] for key in keys],
                *[["orbit.engine.deadline", op_id, 204] for _ in keys]]
    assert sorted(worker) == sorted(expected), worker
save(record)
print(json.dumps({"worker_owner": leg, "operation": op_id, "signed_orders": len(orders), "output_receipts": len(receipts),
                  "old_invocation_matches": True, "replacement_invocation_matches": True, "starts": len(start),
                  "deadlines": len(scheduled), "duplicate_deliveries": len(record["duplicates"]),
                  "journal_records": len(journal), "fences": fence_count}))
