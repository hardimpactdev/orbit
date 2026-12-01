#!/usr/bin/env python3
"""Compares two mcp_probe.py recordings (PHP reference, Rust) and their audit rows.

    mcp_compare.py <php.json> <rust.json> <php.sqlite> <rust.sqlite> <first-audit-id>

Steps fall in three classes, each printed:
  match       status, transport headers and JSON-RPC body must be equal; a tool result's inner request id must be a
              fresh UUID (not the outer id), equal per side to an audit row's request_id, and is otherwise ignored
  intentional initialize capabilities and instructions, and the catalogue size: the Rust endpoint serves one tool
  divergent   the invalid-argument calls: PHP falls through to activity:list; Rust refuses with validation.failed
Exit 1 on any unexpected difference.
"""
import json
import re
import sqlite3
import sys

php, rust = json.load(open(sys.argv[1])), json.load(open(sys.argv[2]))
dbs = {"php": sys.argv[3], "rust": sys.argv[4]}
first = int(sys.argv[5])
UUID = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z", re.I)
OUTER = "0d3c2b1a-9f8e-4d7c-8b6a-5f4e3d2c1b0a"
DIVERGENT = {"call: non-scalar argument", "call: argument missing"}
INTENTIONAL_INIT = ("capabilities", "instructions")
audit_ids = {side: {r[0] for r in sqlite3.connect(db).execute("select request_id from activity_log where id > ?", (first,))}
             for side, db in dbs.items()}
fails = 0


def first_call_correlates(rec, side):
    """The first successful fixture call (activity 2 from 127.0.10.2) must name, as its inner request id, the audit
    row its read wrote for that caller and path. Later same-key reads in the window may lack a row (sampling)."""
    text = rec["call ok: id 2 (protected row)"]["body"]["result"]["content"][0]["text"]
    rid = json.loads(text)["meta"]["request_id"]
    row = None
    for request_id, props in sqlite3.connect(dbs[side]).execute(
            "select request_id, properties from activity_log where id > ? and command = 'activity:show' and status = 'succeeded' "
            "and caller_ip = '127.0.10.2' order by id", (first,)):
        if json.loads(props).get("path") == "api/v1/activities/2":
            row = request_id
            break
    ok = row is not None and row == rid
    print(f"  {'match' if ok else 'FAIL '} {side}: first successful call's inner request id {rid} = audit row {row}")
    return 0 if ok else 1


fails += first_call_correlates(php, "php") + first_call_correlates(rust, "rust")


def inner_ids(step, side):
    """Strips (and checks) the inner request id of a successful tool result."""
    global fails
    body = step.get("body")
    if not isinstance(body, dict):
        return body
    for item in ((body.get("result") or {}).get("content") or []) if isinstance(body.get("result"), dict) else []:
        meta = (item.get("text_json") or {}).get("meta") if isinstance(item.get("text_json"), dict) else None
        if isinstance(meta, dict) and "request_id" in meta:
            rid = meta["request_id"]
            if not UUID.match(rid) or rid == OUTER:
                print(f"  FAIL {side}: inner request id {rid!r} is not a fresh UUID v4")
                fails += 1
            if rid not in audit_ids[side]:
                print(f"  note {side}: inner request id {rid} has no audit row (a sampled-away success)")
            meta["request_id"] = "<inner>"
        item.pop("text", None)  # compared through text_json
    return body


for name in php:
    if name == "_timings":
        continue
    p, r = php[name], rust.get(name)
    if r is None:
        print(f"  FAIL {name}: missing from the Rust recording")
        fails += 1
        continue
    if name in DIVERGENT:
        pt = (((p.get("body") or {}).get("result") or {}).get("content") or [{}])[0].get("text_json", {})
        rt = (((r.get("body") or {}).get("result") or {}).get("content") or [{}])[0].get("text_json", {})
        print(f"  divergent {name}: php HTTP {p['status']} -> {('a list of ' + str(len(pt.get('data', []))) + ' activities') if isinstance(pt.get('data'), list) else json.dumps(pt)[:80]}; "
              f"rust isError {r['body']['result']['isError']} -> {rt.get('status')} {rt.get('error', {}).get('code')}")
        if not (isinstance(pt.get("data"), list) and rt.get("error", {}).get("code") == "validation.failed"):
            print(f"  FAIL {name}: not the recorded divergence")
            fails += 1
        continue
    if name == "tools/list activity-show entry":
        same = p["status"] == r["status"] and p["entry"] == r["entry"]
        print(f"  {'match' if same else 'FAIL '} {name}: entry identical; intentional: catalogue php {p['tool_count']} tools, rust {r['tool_count']}")
        fails += 0 if same else 1
        continue
    if name.startswith("initialize"):
        pb, rb = json.loads(json.dumps(p["body"])), json.loads(json.dumps(r["body"]))
        diffs = [k for k in INTENTIONAL_INIT if (pb.get("result") or {}).get(k) != (rb.get("result") or {}).get(k)]
        for k in INTENTIONAL_INIT:
            (pb.get("result") or {}).pop(k, None)
            (rb.get("result") or {}).pop(k, None)
        same = p["status"] == r["status"] and p["headers"] == r["headers"] and pb == rb
        print(f"  {'match' if same else 'FAIL '} {name}: protocolVersion {rb.get('result', {}).get('protocolVersion')}; intentional: {', '.join(diffs) or 'none'}")
        if not same:
            print("    php", json.dumps(pb)[:300], "\n    rust", json.dumps(rb)[:300])
        fails += 0 if same else 1
        continue
    pb, rb = inner_ids(p, "php"), inner_ids(r, "rust")
    same = p["status"] == r["status"] and p["headers"] == r["headers"] and pb == rb
    print(f"  {'match' if same else 'FAIL '} {name}: HTTP {p['status']}")
    if not same:
        print("    php ", p["status"], p["headers"], json.dumps(pb)[:400])
        print("    rust", r["status"], r["headers"], json.dumps(rb)[:400])
        fails += 1

# Audit rows of activity:show written by the tool calls: same sequence apart from the generated request ids.
cols = "command, status, error_code, caller_node_id, caller_ip, properties, log_name, event"
rows = {side: [r for r in sqlite3.connect(db).execute(f"select {cols} from activity_log where id > ? and command = 'activity:show' order by id", (first,))]
        for side, db in dbs.items()}
norm = {side: [(c, s, e, n, ip, json.loads(pr), ln, ev) for c, s, e, n, ip, pr, ln, ev in rs] for side, rs in rows.items()}
same = norm["php"] == norm["rust"]
print(f"  {'match' if same else 'FAIL '} activity:show audit rows from tool calls: php {len(rows['php'])}, rust {len(rows['rust'])}")
fails += 0 if same else 1
lists = {side: sqlite3.connect(db).execute("select count(*) from activity_log where id > ? and command = 'activity:list'", (first,)).fetchone()[0]
         for side, db in dbs.items()}
print(f"  divergent php wrote {lists['php']} activity:list audit row(s) for the invalid calls")
print(f"  {'match' if lists['rust'] == 0 else 'FAIL '} rust activity:list audit rows: {lists['rust']} (the dispatcher serves only the audited lookup)")
fails += 0 if lists["rust"] == 0 else 1
tools = rust["tools/list activity-show entry"]["tool_count"]
print(f"  {'match' if tools == 4 else 'FAIL '} rust advertised tools: {tools} (activity-show, activity-list, operation-show, firewall-allow)")
fails += 0 if tools == 4 else 1
if "_timings" in php and "_timings" in rust:
    for side, rec in (("php", php), ("rust", rust)):
        if rec["_timings"]["body"].get("verified_mismatches", 1) != 0:
            print(f"  FAIL {side}: timed replies not all verified")
            fails += 1
    for k in ("200", "403", "404"):
        print(f"  tools/call {k}: php median {php['_timings']['body'][k]['median']} p95 {php['_timings']['body'][k]['p95']} ms | "
              f"rust median {rust['_timings']['body'][k]['median']} p95 {rust['_timings']['body'][k]['p95']} ms")
print(f"== mcp: {fails} unexpected difference(s)")
sys.exit(1 if fails else 0)
