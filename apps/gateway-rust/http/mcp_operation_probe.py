#!/usr/bin/env python3
"""MCP operation-show, and an alert Activity followed to its Operation, PHP vs Rust, on the linked fixtures.

    mcp_operation_probe.py <php-port> <rust-port> <php.sqlite> <rust.sqlite> [timed-calls]

Prints one line per check and exits 1 on an unexpected difference. A successful call's inner request id must be a
fresh UUID; for the first call of a caller and Operation it must also be that call's only new audit row, with the
Operation as subject.
"""
import http.client
import json
import re
import sqlite3
import statistics
import sys
import time

php_port, rust_port = int(sys.argv[1]), int(sys.argv[2])
dbs = {"php": sys.argv[3], "rust": sys.argv[4]}
timed = int(sys.argv[5]) if len(sys.argv) > 5 else 100
ports = {"php": php_port, "rust": rust_port}
UUID4 = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z")
ALERT = 20
fails = 0


def check(label, ok, detail=""):
    global fails
    print(f"  {'ok  ' if ok else 'FAIL'} {label}{(': ' + detail) if detail else ''}")
    fails += 0 if ok else 1


def rpc(side, peer, payload, conn=None):
    conn = conn or http.client.HTTPConnection("127.0.0.1", ports[side], timeout=15, source_address=(peer, 0))
    conn.request("POST", "/mcp", body=json.dumps(payload), headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    r = conn.getresponse()
    return conn, r.status, json.loads(r.read() or b"null")


def call(side, peer, tool, args, conn=None):
    conn, status, body = rpc(side, peer, {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": tool, "arguments": args}}, conn)
    if status != 200 or "result" not in body:
        return conn, status, None, body
    result = body["result"]
    return conn, status, result["isError"], json.loads(result["content"][0]["text"])


def last_id(side):
    return sqlite3.connect(dbs[side]).execute("select max(id) from activity_log").fetchone()[0]


def new_rows(side, since, command):
    return sqlite3.connect(dbs[side]).execute(
        "select request_id, status, error_code, subject_type, subject_id, target_node_id from activity_log where id > ? and command = ? order by id",
        (since, command)).fetchall()


def both(label, peer, tool, args, want_error, correlate=None):
    """One call per side. Compares the results with each inner id checked and set aside; with correlate=(command,
    subject id), also requires each side's inner id to be its only new audit row for that command."""
    marks = {side: last_id(side) for side in ports}
    out = {side: call(side, peer, tool, args)[1:] for side in ports}
    (ps, pe, pb), (rs, re_, rb) = out["php"], out["rust"]
    inner = {}
    for side, (_, _, body) in out.items():
        meta = body.get("meta") if isinstance(body, dict) else None
        if isinstance(meta, dict) and "request_id" in meta:
            inner[side] = meta["request_id"]
            meta["request_id"] = "<inner>"
    same = ps == rs == 200 and pe == re_ == want_error and pb == rb
    check(label, same, f"isError {pe}, {json.dumps(pb)[:150]}" + ("" if same else f" | rust {json.dumps(rb)[:220]}"))
    for side, rid in inner.items():
        if not UUID4.match(rid):
            check(f"  {side} inner request id is a fresh UUID", False, rid)
    if correlate:
        command, subject = correlate
        check("  both sides returned an inner request id", set(inner) == set(ports), json.dumps(inner))
        for side in ports:
            rows = new_rows(side, marks[side], command)
            rid = inner.get(side)
            ok = rid is not None and len(rows) == 1 and rows[0][0] == rid
            if command == "operation:show":
                ok = ok and rows[0][3] == "App\\Models\\Operation" and rows[0][4] == subject
            check(f"  {side} inner id is its own {command} audit row's", ok, f"inner {rid}, rows {rows}")
    return pb


print("== catalogue")
entries = {}
for side in ports:
    _, _, body = rpc(side, "127.0.10.2", {"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    entries[side] = {t["name"]: t for t in body["result"]["tools"]}
check("operation-show entry identical", entries["php"].get("operation-show") == entries["rust"].get("operation-show") is not None)
check("firewall-allow entry identical", entries["php"].get("firewall-allow") == entries["rust"].get("firewall-allow") is not None)
check("rust catalogue matches the ported tools", sorted(entries["rust"]) == [
    "activity-list", "activity-show", "firewall-allow", "firewall-deny", "firewall-list", "firewall-remove", "operation-show"],
      json.dumps(sorted(entries["rust"])))

print("== the alert Activity names its Operation")
alert = both(f"activity-show {ALERT} (the overdue alert), caller with a Gateway edge", "127.0.10.2", "activity-show", {"activity": ALERT}, False,
             correlate=("activity:show", ALERT))
operation_id = alert["data"]["properties"]["operation_id"]
check("the alert's properties.operation_id", operation_id == 10, str(operation_id))

print("== follow it with operation-show")
op = both(f"operation-show {operation_id}, caller with an edge to the owner node only", "127.0.10.7", "operation-show", {"operation": operation_id}, False,
          correlate=("operation:show", operation_id))
check("the Operation is the alert's: same id, kind and target", op["data"]["id"] == operation_id
      and op["data"]["kind"] == alert["data"]["properties"]["kind"] and op["data"]["target_id"] == alert["data"]["properties"]["target_id"])
denied = both(f"operation-show {operation_id}, caller without edges", "127.0.10.3", "operation-show", {"operation": operation_id}, True)
check("denied with the owner node as serving node", denied.get("status") == 403 and denied["error"]["code"] == "node_access.required"
      and denied["error"]["details"]["serving_node"] == {"id": 6, "name": "spike-worker-node"})
both("operation-show 11 (Gateway fallback), caller with an edge to node 6 only", "127.0.10.7", "operation-show", {"operation": 11}, True)
both("operation-show 11 (Gateway fallback), first call of the serving host", "127.0.10.5", "operation-show", {"operation": 11}, False,
     correlate=("operation:show", 11))

print("== arguments and errors")
both("operation as a string", "127.0.10.2", "operation-show", {"operation": "10"}, False)
both("after_sequence 0", "127.0.10.2", "operation-show", {"operation": 10, "after_sequence": 0}, False)
both("after_sequence null is skipped", "127.0.10.2", "operation-show", {"operation": 10, "after_sequence": None}, False)
both("422 after_sequence -1", "127.0.10.2", "operation-show", {"operation": 10, "after_sequence": -1}, True)
both("404 missing", "127.0.10.2", "operation-show", {"operation": 999}, True)
historical = both("historical Conn launch", "127.0.10.2", "operation-show", {"operation": 15}, False)
check("the historical Operation keeps its id and kind", historical.get("data", {}).get("id") == 15
      and historical.get("data", {}).get("kind") == "conn.launch")
both("404 non-numeric (route constraint, details [])", "127.0.10.2", "operation-show", {"operation": "abc"}, True)
for side in ports:
    _, status, body = rpc(side, "127.0.10.9", {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "operation-show", "arguments": {"operation": 10}}})
    check(f"{side}: unknown peer gets the outer HTTP 403", status == 403 and body["error"]["code"] == "peer.identity_unknown")
mark = last_id("rust")
_, _, is_error, body = call("rust", "127.0.10.2", "operation-show", {})
check("rust: operation-show without an id is refused before dispatch", is_error is True and body["error"]["code"] == "validation.failed"
      and new_rows("rust", mark, "operation:list") == [] and new_rows("rust", mark, "operation:show") == [])
_, _, is_error, body = call("php", "127.0.10.2", "operation-show", {})
print(f"  divergent php: the same call returns isError {is_error}: {json.dumps(body)[:160]} (PHP's dispatcher empties the path segment)")

print("== warm verified tools/call latency (each reply checked after its timer stops)")
for label, peer, tool_name, args, ok in (
        ("operation-show 200 (owner edge)", "127.0.10.7", "operation-show", {"operation": 10}, lambda e, b: e is False and b["data"]["id"] == 10),
        ("operation-show 403", "127.0.10.3", "operation-show", {"operation": 10}, lambda e, b: e is True and b["status"] == 403),
        ("operation-show 404", "127.0.10.2", "operation-show", {"operation": 999}, lambda e, b: e is True and b["status"] == 404),
        ("activity-show of the alert", "127.0.10.2", "activity-show", {"activity": ALERT}, lambda e, b: e is False and b["data"]["properties"]["operation_id"] == 10)):
    line = []
    for side in ports:
        conn, samples, bad = None, [], 0
        for i in range(20 + timed):
            t = time.perf_counter()
            conn, status, is_error, body = call(side, peer, tool_name, args, conn)
            elapsed = (time.perf_counter() - t) * 1000
            if status != 200 or not ok(is_error, body):
                bad += 1
            elif i >= 20:
                samples.append(elapsed)
        if bad:
            check(f"{side} {label}: every timed reply verified", False, f"{bad} mismatches")
            continue
        samples.sort()
        line.append(f"{side} median {statistics.median(samples):.3f} p95 {samples[int(len(samples) * 0.95)]:.3f}")
    print(f"  {label:32} " + " | ".join(line) + " ms")
print(f"== mcp operation: {fails} unexpected difference(s)")
sys.exit(1 if fails else 0)
