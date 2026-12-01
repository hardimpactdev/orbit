"""Cross-check observed wire messages with the bound operation's durable step journal."""
import json
from pathlib import Path
import sqlite3
import sys

directory, operation, owner = Path(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
with sqlite3.connect(directory / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    row = db.execute("select state,input from operations where id=?", (operation,)).fetchone()
    state = json.loads(row["state"])
    steps = [dict(s) for s in db.execute(
        "select name,node_id,action,sends,first_sent_ms,done_ms,status from operation_engine_steps where operation_id=? order by id", (operation,))]
engine = state["engine"]
journal = {s["name"]: s for s in steps}
observed = [json.loads(line) for line in (directory / "tap.log").read_text().splitlines()]
orders = [o for o in observed if o["channel"] == "orders" and o["operation"].startswith(f"{operation}:")]
receipts = [r for r in observed if r["channel"] == "receipts" and str(r["operation"]).startswith(f"{operation}:")]
reads = [o for o in observed if o["channel"] == "reads" and engine["started_ms"] <= o["at_ms"] <= engine["finished_ms"]]
accepted = int((directory / "accepted-ms").read_text())
gap = min(o["at_ms"] for o in orders if o["operation"].startswith(f"{operation}:withdraw-")) - max(
    s["done_ms"] for s in steps if s["name"].startswith("dns-"))
bound = engine.get("owner", "php")
print(json.dumps({"operation": operation, "owner": bound, "run": state["swamp_run_id"], "accepted_ms": accepted,
                  "finished_ms": engine["finished_ms"], "elapsed_ms": engine["finished_ms"]-accepted,
                  "dns_to_withdraw_ms": gap, "orders": orders, "signed_order_count": len(orders),
                  "signed_core_reads": reads, "receipts": receipts, "steps": steps}, separators=(",", ":")))
admitted = json.loads((directory / "admission").read_text())["data"]
terminal = json.loads((directory / "poll").read_text())["data"]
assert admitted["id"] == terminal["id"] == operation and admitted["target_id"] == terminal["result"]["route_id"]
assert state["swamp_run_id"] == f"engine-{operation}" and bound == owner
assert all(o["signed"] for o in orders+reads)
assert reads and all(o["action"] == "file.read" and o["path"] == "/etc/caddy/Caddyfile" and
                     o["node"] == "2" and o["range"]["length"] > 0 for o in reads)
assert reads[0]["range"]["offset"] == 0
assert gap >= 31000 and engine["finished_ms"] > accepted
assert all(s["status"] == "done" for s in steps)
for step in steps:
    if step["node_id"]:
        signed = [o for o in orders if o["operation"] == f"{operation}:{step['name']}"]
        assert len(signed) == step["sends"] and all(o["action"] == step["action"] for o in signed)
        if signed:
            expected = "output" if step["action"] in ("file.read", "account.read") else "applied"
            assert any(r["operation"] == signed[0]["operation"] and r["status"] == expected and
                       r["subject"] == f"orbit.receipts.{step['node_id']}" for r in receipts)
assert len(orders) == sum(s["sends"] for s in steps if s["node_id"])
print("measurement_verified=true")
