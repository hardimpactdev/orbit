#!/usr/bin/env python3
"""End-to-end driver: commit overdue alerts in PHP, follow each to its signed delivery and its Activity row, and read
that row back through PHP and Rust: readiness by HTTP GET as a separate caller, verification by MCP activity-show.

    e2e.py <root> <php-port> <rust-port> <alerts-per-path>

Expects bin/e2e.sh's environment: the PHP harness path in SPIKE_HARNESS, SPIKE_COMMIT_LOG, the webhook log at
<root>/hook.log, and DB_DATABASE. Per path it commits one alert at a time and waits for its row to read
`succeeded` through the Rust route before committing the next. Latencies are raw wall-clock times from the commit
(nothing subtracted). Exits 1 on any failed check.
"""
import http.client
import json
import os
import sqlite3
import statistics
import subprocess
import sys
import threading
import time
import uuid

root, php_port, rust_port, per_path = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
harness, commit_log, db_path = os.environ["SPIKE_HARNESS"], os.environ["SPIKE_COMMIT_LOG"], os.environ["DB_DATABASE"]
hook_log = f"{root}/hook.log"
MCP_CALLER = "127.0.10.2"   # verifies through MCP; its audit sample stays unused until then
POLLER = "127.0.10.5"       # the serving host: an authorized caller of its own, for readiness polling only
fails = 0


def check(label, ok, detail=""):
    global fails
    print(f"  {'ok  ' if ok else 'FAIL'} {label}{(': ' + detail) if detail else ''}")
    fails += 0 if ok else 1


def lines(path):
    try:
        return [json.loads(line) for line in open(path) if line.strip()]
    except FileNotFoundError:
        return []


def read(port, activity, rid, peer=POLLER):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10, source_address=(peer, 0))
    conn.request("GET", f"/api/v1/activities/{activity}", headers={"Accept": "application/json", "X-Orbit-Request-Id": rid})
    r = conn.getresponse()
    return r.status, json.loads(r.read())


def db():
    return sqlite3.connect(db_path, timeout=5)


def harness_run(*args):
    out = subprocess.run(["php", harness, *args], capture_output=True, text=True, timeout=60)
    if out.returncode != 0:
        raise SystemExit(f"harness {args} failed: {out.stderr.strip()[:300]}")


def mcp_show(port, activity):
    """POST /mcp tools/call activity-show as MCP_CALLER; returns (isError, parsed tool text)."""
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10, source_address=(MCP_CALLER, 0))
    conn.request("POST", "/mcp", body=json.dumps({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                                                 "params": {"name": "activity-show", "arguments": {"activity": activity}}}),
                 headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    result = json.loads(conn.getresponse().read())["result"]
    return result["isError"], json.loads(result["content"][0]["text"])


def one(command, label):
    """Commits one alert. A watcher started before the PHP command sees the new row and polls it (as POLLER) until it
    reads `succeeded`, so the readable time is the earliest observed visibility, within the 2 ms poll interval."""
    baseline = db().execute("select coalesce(max(id), 0) from activity_log").fetchone()[0]
    seen = {}

    def watch():
        end = time.time() + 20
        while time.time() < end and "readable_at" not in seen:
            if "row_id" not in seen:
                got = db().execute("select id from activity_log where id > ? and command = 'operation:overdue-alert' order by id limit 1",
                                   (baseline,)).fetchone()
                if got:
                    seen["row_id"] = got[0]
            if "row_id" in seen:
                status, body = read(rust_port, seen["row_id"], str(uuid.uuid4()))
                if status == 200 and body["data"]["status"] == "succeeded":
                    seen["readable_at"] = time.time()
            time.sleep(0.002)

    watcher = threading.Thread(target=watch)
    watcher.start()
    before = len(lines(commit_log))
    harness_run(*command)
    mark = lines(commit_log)[before]
    watcher.join()
    rid, committed = mark["request_id"], mark["committed_at"]
    row_rid = db().execute("select request_id from activity_log where id = ?", (seen.get("row_id", -1),)).fetchone()
    end = time.time() + 10
    delivered = None
    while time.time() < end and delivered is None:
        delivered = next((h for h in lines(hook_log) if h.get("request_id") == rid), None)
        time.sleep(0.002)
    return {"path": label, "request_id": rid, "committed_at": committed, "hook": delivered, "row_id": seen.get("row_id"),
            "row_matches": bool(row_rid) and row_rid[0] == rid, "readable_at": seen.get("readable_at")}


def verify(result):
    """Through POST /mcp on both runtimes: the same row, carrying the origin request id and the webhook receipt; each
    tool call's inner request id is its own (not the origin's) and names its own read-audit row."""
    rid, row_id = result["request_id"], result["row_id"]
    php_err, php_tool = mcp_show(php_port, row_id)
    rust_err, rust_tool = mcp_show(rust_port, row_id)
    check(f"{result['path']}: MCP activity-show on PHP and Rust returns the same row {row_id}",
          not php_err and not rust_err and php_tool["data"] == rust_tool["data"])
    d = rust_tool["data"]
    check(f"{result['path']}: row carries the originating request id and the webhook receipt",
          d["request_id"] == rid and d["properties"].get("request_id") == rid and d["properties"].get("webhook") == {"outcome": "done"}
          and d["status"] == "succeeded" and d["command"] == "operation:overdue-alert", f"origin {rid}")
    inner = {"php": php_tool["meta"]["request_id"], "rust": rust_tool["meta"]["request_id"]}
    check(f"{result['path']}: inner MCP request ids are fresh and distinct from the origin",
          len({rid, inner["php"], inner["rust"]}) == 3, f"php {inner['php']}, rust {inner['rust']}")
    path = f"api/v1/activities/{row_id}"
    for side, inner_id in inner.items():
        row = db().execute("select caller_ip, properties, status from activity_log where command = 'activity:show' and request_id = ?",
                           (inner_id,)).fetchone()
        check(f"{result['path']}: {side} MCP read wrote its audit row under its inner id",
              row is not None and row[0] == MCP_CALLER and json.loads(row[1]).get("path") == path and row[2] == "succeeded")


def ms(a, b):
    return None if a is None or b is None else round((b - a) * 1000, 1)


def summary(label, results):
    hooks = [h for h in lines(hook_log) if h.get("request_id") in {r["request_id"] for r in results}]
    ids = [h["request_id"] for h in hooks]
    check(f"{label}: every alert delivered exactly once with a valid signature",
          len(ids) == len(set(ids)) == len(results) and all(h["sig_ok"] is True for h in hooks),
          f"{len(ids)} deliveries, {len(set(ids))} distinct, {len(results)} alerts")
    check(f"{label}: every watched row is the committed alert's", all(r["row_matches"] for r in results))
    deliv = [ms(r["committed_at"], (r["hook"] or {}).get("at")) for r in results]
    ready = [ms(r["committed_at"], r["readable_at"]) for r in results]
    ok = [x for x in deliv if x is not None], [x for x in ready if x is not None]
    check(f"{label}: all {len(results)} alerts delivered and readable", len(ok[0]) == len(ok[1]) == len(results))
    if ok[0] and ok[1]:
        print(f"  {label}: commit→signed delivery (receiver clock) median {statistics.median(ok[0])} ms, max {max(ok[0])} ms; "
              f"commit→first observed `succeeded` via Rust GET, polled from before the commit, median {statistics.median(ok[1])} ms, max {max(ok[1])} ms")
    return {"delivery_ms": deliv, "readable_ms": ready}


print("== negative: rollbacks commit nothing, so nothing is produced, queued, delivered or written")
rows_before = db().execute("select count(*) from activity_log where command = 'operation:overdue-alert'").fetchone()[0]
hooks_before, producer_before, commits_before = len(lines(hook_log)), len(lines(os.environ["SPIKE_PRODUCER_LOG"])), len(lines(commit_log))
harness_run("native-rollback")
harness_run("rollback", "tasks")
time.sleep(2)
check("rollback: no commit mark", len(lines(commit_log)) == commits_before)
check("rollback: no producer call", len(lines(os.environ["SPIKE_PRODUCER_LOG"])) == producer_before)
check("rollback: no delivery", len(lines(hook_log)) == hooks_before)
check("rollback: no Activity row", db().execute("select count(*) from activity_log where command = 'operation:overdue-alert'").fetchone()[0] == rows_before)

report = {}
for label, command in (("native (socket producer → laravel-rust worker)", ["native-dispatch", "1"]),
                       ("PHP reference (Laravel job → horizon:work)", ["dispatch", "1", "tasks"])):
    print(f"== {label}: {per_path} alerts, one at a time")
    results = [one(command, label) for _ in range(per_path)]
    report[label] = summary(label, results)
    verify(results[0])
json.dump(report, open(f"{root}/e2e.json", "w"), indent=1)
print(f"== e2e: {fails} failed check(s)")
sys.exit(1 if fails else 0)
