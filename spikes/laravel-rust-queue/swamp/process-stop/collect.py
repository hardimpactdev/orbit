"""Correlate the Open/Done records with the signed bus and ordinary PHP responses."""
import json
from pathlib import Path
import sqlite3
import sys
import time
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
    with urllib.request.urlopen(url, timeout=3) as response:
        info = json.load(response)
    return {
        c["name"]: {k: c[k] for k in ("num_redelivered", "num_ack_pending", "ack_floor", "delivered")}
        for account in info["account_details"] for stream in account["stream_detail"]
        for c in stream.get("consumer_detail", []) if c["name"] in ("gateway-engine", "gateway-receipts", "node-2")
    }


accepted = read("accepted")["envelope"]
op_id = accepted["data"]["id"]
key = f"{op_id}:converge"
fields = "id, operation_id, name, node_id, action, target, status, sends, budget_ms, resend_ms, first_sent_ms, first_order_expires_ms, resend_at_ms, done_ms, late"
with sqlite3.connect(d / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    operation = dict(db.execute("SELECT id,kind,target_type,target_id,node_id,request_id,status,triggered_by,input,state "
                                "FROM operations WHERE id=?", (op_id,)).fetchone())
    steps = [dict(row) for row in db.execute(f"SELECT {fields} FROM operation_engine_steps WHERE operation_id=?", (op_id,))]
    fence_count = db.execute("SELECT COUNT(*) FROM operations WHERE lock_key = 'process:1'").fetchone()[0]
operation["state"] = json.loads(operation["state"])
operation["input"] = json.loads(operation["input"])
expected_owner = "rust" if leg == "rust" else None
record = {"operation": operation, "steps": steps, "fences": fence_count}
save(record)

# Wait beyond the normal 15s scheduled resend point to distinguish a settled deadline from a duplicate order.
deadline = time.monotonic() + 21
while True:
    seen = lines("delivery.log")
    engine = [e for e in seen if e["sid"] == 1 and e["body"].get("operation") == op_id]
    receipts = [e for e in seen if e["sid"] == 2 and e["body"].get("line", {}).get("operation") == key]
    orders = [e for e in seen if e["sid"] == 3 and e["body"].get("operation") == key]
    durables = consumer_state()
    has_deadline = any(e["subject"] == "orbit.engine.deadline" for e in engine)
    if has_deadline and all(c["num_ack_pending"] == 0 for c in durables.values()):
        break
    if time.monotonic() >= deadline:
        break
    time.sleep(.2)

tap = [e for e in lines("tap.log")
       if e["body"] and (e["body"].get("operation") == op_id
       or e["body"].get("payload", {}).get("operation") == key
       or e["body"].get("line", {}).get("operation") == key)]
journal = [e for e in lines("executor-journal.jsonl") if e.get("operation") == key]
start = [e for e in engine if e["subject"] == "orbit.engine.start"]
scheduled = [e for e in engine if e["subject"] == "orbit.engine.deadline"]
deliveries = [*engine, *receipts]
for event in deliveries:
    ack = event["ack"].split(".")
    event["delivery_number"] = int(ack[-5]) if len(ack) >= 9 and ack[0:2] == ["$JS", "ACK"] else None
record.update(orders=orders, receipts=receipts, starts=start, deadlines=scheduled, tap=tap, journal=journal,
              durables=durables, duplicates=[e for e in deliveries if e["delivery_number"] not in (None, 1)])
save(record)

assert operation["target_id"] == 1 and operation["node_id"] == 2 and operation["kind"] == "process.stop", operation
assert operation["request_id"] == accepted["meta"]["request_id"], "request id mismatch"
assert operation["input"]["caller_node_id"] == 1 and operation["input"]["on_demand"] is False, operation
assert operation["input"]["desired"] == "running" and operation["input"]["runtime"] == "systemd", operation
assert operation["state"]["swamp_run_id"] == f"engine-{op_id}", operation
assert operation["state"]["engine"].get("owner") == expected_owner, operation
assert fence_count == 0, "Process fence remained after completion"
assert len(steps) == len(orders) == len(receipts) == len(start) == len(scheduled) == 1, {
    "steps": len(steps), "orders": len(orders), "receipts": len(receipts), "starts": len(start), "deadlines": len(scheduled),
}
step, = steps
order = orders[0]["body"]
line = receipts[0]["body"]["line"]
assert step["name"] == "converge" and step["status"] == "done" and step["sends"] == 1 and step["node_id"] == 2, step
assert step["budget_ms"] == 120000 and step["resend_ms"] == 15000 and step["late"] == 0, step
assert step["first_sent_ms"] <= step["done_ms"] and step["first_order_expires_ms"] == order["expires_ms"], step
assert orders[0]["signature_verified"] and orders[0]["subject"] == "orbit.node.2.orders" and str(order["node"]) == "2", orders
assert step["action"] == order["action"] == line["action"] == "systemd.unit.ensure", record
assert step["target"] == order["target"] == line["target"] == "2:process-1", record
assert order["input"] == {"unit": "orbit-process-1-chart-worker.service", "enabled": False, "state": "stopped",
                            "budget_ms": 20000, "strict": True, "final_stop": True}, order
assert receipts[0]["subject"] == "orbit.receipts.2" and str(receipts[0]["body"]["node"]) == "2", receipts
assert line["status"] == "applied" and line["changes"] == 2 and line["repeat"] is False, line
assert [e["record"] for e in journal] == ["seen", "open", "done"], journal
assert all(e["nonce"] == order["nonce"] and e["action"] == order["action"] and e["target"] == order["target"]
           for e in journal), journal
assert journal[1]["input"] == order["input"] and journal[2]["outcome"] == {"status": "applied", "changes": 2}, journal
assert all(e["expires_ms"] == order["expires_ms"] for e in journal[:2]), journal
assert f'Nats-Msg-Id: {order["nonce"]}' in receipts[0]["headers"], receipts
assert f"Nats-Scheduler: orbit.engine.schedule.{op_id}.converge.1" in scheduled[0]["headers"], scheduled
assert scheduled[0]["body"]["step"] == step["name"] and scheduled[0]["at_ms"] >= step["resend_at_ms"], scheduled
assert all(e["delivery_number"] == 1 for e in deliveries), deliveries
assert set(durables) == {"gateway-engine", "gateway-receipts", "node-2"}, durables
assert all(c["num_ack_pending"] == c["num_redelivered"] == 0 for c in durables.values()), durables
assert {e["subject"] for e in tap if e["via"] == "jetstream"} == {"orbit.engine.start", "orbit.engine.deadline"}, tap
access = (d / "routing/fpm-access.log").read_text().splitlines()
caddy = [event for event in lines("routing/caddy-access.jsonl")
         if event.get("request", {}).get("method") == "POST"]
assert len(caddy) == 1 and caddy[0]["request"]["uri"] == "/api/v1/processes/1/stop" and caddy[0]["status"] == 202, caddy
post = [line for line in access if line.endswith("POST /index.php 202")]
assert len(post) == 1 and "/apps/gateway/public/index.php" in post[0], post
terminal = read("polls")[-1]["envelope"]["data"]
assert terminal["id"] == op_id and terminal["target_id"] == operation["target_id"] and terminal["kind"] == operation["kind"], terminal
assert terminal["status"] == operation["status"] == "succeeded", terminal
record["ordinary_ingress"] = {"fpm": post[0], "uri": caddy[0]["request"]["uri"], "status": caddy[0]["status"]}
if leg == "rust":
    def traces(name, prefix):
        return [json.loads(row[len(prefix):]) for row in (d / name).read_text().splitlines() if row.startswith(prefix)]

    ingress = traces("server.log", "family-ingress ")
    worker = traces("worker.log", "engine-delivery ")
    record["rust_observation"] = {"ingress": ingress, "worker": worker}
    save(record)
    assert ingress == [["POST", "/api/v1/processes/1/stop", "10.231.0.1", 202]], ingress
    expected = [["orbit.engine.start", op_id, 204], ["receipt", 2, key, 204], ["orbit.engine.deadline", op_id, 204]]
    assert sorted(worker) == sorted(expected), worker
save(record)
print(json.dumps({"worker_owner": leg, "operation": op_id, "step": key, "signature_verified": True,
                  "strict_final_stop": True, "signed_orders": len(orders), "applied_receipts": len(receipts),
                  "changes": line["changes"], "starts": len(start), "deadlines": len(scheduled),
                  "duplicate_deliveries": len(record["duplicates"]), "journal_records": len(journal), "fences": fence_count}))
