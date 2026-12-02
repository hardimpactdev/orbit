"""Cross-check observed wire messages with the bound operation's durable step journal."""
import hashlib
import json
from pathlib import Path
import sqlite3
import sys

directory, operation, owner = Path(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
expected_only = sys.argv[4:] == ["--expected-caddy-digest"]
with sqlite3.connect(directory / "gateway.sqlite") as db:
    db.row_factory = sqlite3.Row
    row = db.execute("select state,input from operations where id=?", (operation,)).fetchone()
    if expected_only:
        capture = json.loads(row["input"])
        (site,) = capture["route_lifecycle"]["plan"]["retire"]["caddy"]
        print(hashlib.sha256(site["content"].encode()).hexdigest())
        sys.exit(0)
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
last_dns = max(s["done_ms"] for s in steps if s["name"].startswith("dns-"))
gap = min(o["at_ms"] for o in orders if o["operation"].startswith(f"{operation}:withdraw-")) - last_dns
read_gap = min(o["at_ms"] for o in orders if o["operation"].startswith(f"{operation}:caddyread-")) - last_dns
file_bytes = int((directory / "caddy-before-bytes").read_text())
poll_elapsed = int((directory / "terminal-poll-ms").read_text()) - accepted
bound = engine.get("owner", "php")
print(json.dumps({"operation": operation, "owner": bound, "run": state["swamp_run_id"], "accepted_ms": accepted,
                  "finished_ms": engine["finished_ms"], "elapsed_ms": engine["finished_ms"]-accepted,
                  "dns_to_withdraw_ms": gap, "dns_to_caddy_read_ms": read_gap,
                  "first_terminal_poll_elapsed_ms": poll_elapsed, "caddy_before_bytes": file_bytes, "orders": orders, "signed_order_count": len(orders),
                  "signed_core_reads": reads, "receipts": receipts, "steps": steps}, separators=(",", ":")))
admitted = json.loads((directory / "admission").read_text())["data"]
terminal = json.loads((directory / "poll").read_text())["data"]
assert admitted["id"] == terminal["id"] == operation and admitted["target_id"] == terminal["result"]["route_id"]
assert state["swamp_run_id"] == f"engine-{operation}" and bound == owner
assert all(o["signed"] for o in orders+reads)
assert reads and all(o["action"] == "file.read" and o["path"] == "/etc/caddy/Caddyfile" and
                     o["node"] == "2" and o["range"]["length"] > 0 for o in reads)
assert reads[0]["range"]["offset"] == 0
assert gap >= 31000 and read_gap >= 31000 and engine["finished_ms"] > accepted
assert len(orders) == len(receipts) == 9
assert [r["range"]["offset"] for r in reads] == list(range(0, file_bytes, 32768))
assert all(r["range"]["length"] == 32768 for r in reads)
applied = max(r["at_ms"] for r in receipts if r["operation"].startswith(f"{operation}:withdraw-") and r["status"] == "applied")
absent = max(r["at_ms"] for r in receipts if r["operation"].startswith(f"{operation}:poll-") and r["status"] == "applied")
leaves = min(o["at_ms"] for o in orders if o["operation"].startswith((f"{operation}:leaf-", f"{operation}:leafhome-")))
assert applied <= absent <= leaves
if owner == "rust":
    (entry,) = [o for o in orders if o["operation"].startswith(f"{operation}:caddyread-")]
    (publication,) = [o for o in orders if o["operation"].startswith(f"{operation}:withdraw-")]
    assert entry["link_revision"]
    staged = publication["staged_caddy"]
    assert staged["guard"]["state"] == "present" and staged["guard"]["type"] == "file"
    assert staged["owner"] == {"user": "root", "group": "caddy", "mode": "0640"}
    assert staged["replace"] == "if_different" and staged["validator_user"] == "caddy"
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
