#!/usr/bin/env python3
"""MCP activity-list (and the discover-then-show chain), PHP vs Rust, on the list fixtures.

    mcp_list_probe.py <php-port> <rust-port> <php.sqlite> <rust.sqlite> [timed-calls]

Prints one line per check and exits 1 on an unexpected difference. Tool results are compared as parsed JSON, with
each side's inner request id (meta.request_id) checked separately: a fresh UUID, not the outer one, and, for the first
successful list call of each caller, equal to that call's audit row.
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
OUTER = "0d3c2b1a-9f8e-4d7c-8b6a-5f4e3d2c1b0a"
ORIGIN = "b2000000-0000-4000-8000-000000000110"
UUID4 = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z")
fails = 0


def check(label, ok, detail=""):
    global fails
    print(f"  {'ok  ' if ok else 'FAIL'} {label}{(': ' + detail) if detail else ''}")
    fails += 0 if ok else 1


def rpc(side, peer, payload, conn=None):
    conn = conn or http.client.HTTPConnection("127.0.0.1", ports[side], timeout=15, source_address=(peer, 0))
    conn.request("POST", "/mcp", body=json.dumps(payload),
                 headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream", "X-Orbit-Request-Id": OUTER})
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


def list_rows(side, since):
    return sqlite3.connect(dbs[side]).execute(
        "select request_id, status, error_code, caller_ip from activity_log where id > ? and command = 'activity:list' order by id", (since,)).fetchall()


def both(label, peer, tool, args, want_error, want_ids=None, correlate=False):
    """One call on each side; compares results with inner ids checked and set aside."""
    out = {}
    marks = {side: last_id(side) for side in ports}
    for side in ports:
        _, status, is_error, body = call(side, peer, tool, args)
        out[side] = (status, is_error, body)
    (ps, pe, pb), (rs, re_, rb) = out["php"], out["rust"]
    inner = {}
    for side, (_, _, body) in out.items():
        meta = body.get("meta") if isinstance(body, dict) else None
        if isinstance(meta, dict) and "request_id" in meta:
            inner[side] = meta["request_id"]
            meta["request_id"] = "<inner>"
    same = ps == rs == 200 and pe == re_ == want_error and pb == rb
    ids = [r["id"] for r in pb["data"]] if isinstance(pb, dict) and isinstance(pb.get("data"), list) else None
    check(label, same and (want_ids is None or ids == want_ids),
          f"isError {pe}" + (f", ids {ids}" if ids is not None else f", {json.dumps(pb)[:140]}") + ("" if same else f" | rust {json.dumps(rb)[:200]}"))
    for side, rid in inner.items():
        if not UUID4.match(rid) or rid == OUTER:
            check(f"  {side} inner request id is fresh", False, rid)
    if correlate:
        check("  both sides returned an inner request id", set(inner) == {"php", "rust"}, json.dumps(inner))
        for side in ports:
            rid = inner.get(side)
            rows = list_rows(side, marks[side])
            check(f"  {side} call's inner id is its own audit row's", rid is not None and len(rows) == 1 and rows[0][0] == rid,
                  f"inner {rid}, rows {[r[0] for r in rows]}")
    return pb, inner


print("== catalogue")
entries = {}
for side in ports:
    _, _, body = rpc(side, "127.0.10.2", {"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    entries[side] = {t["name"]: t for t in body["result"]["tools"] if t["name"] in ("activity-list", "activity-show")}
check("activity-list entry identical", entries["php"].get("activity-list") == entries["rust"].get("activity-list") is not None)
check("activity-show entry identical", entries["php"].get("activity-show") == entries["rust"].get("activity-show") is not None)

print("== discover by origin request id, then show the attempt it found")
found, _ = both("list request_id=<origin> (first list call of 127.0.10.2)", "127.0.10.2", "activity-list", {"request_id": ORIGIN}, False, [111, 110], correlate=True)
first = found["data"][0]["id"]
shown = {}
for side in ports:
    _, _, is_error, body = call(side, "127.0.10.2", "activity-show", {"activity": first})
    shown[side] = (is_error, body)
check(f"activity-show {first} on both: same row, the origin's attempt",
      shown["php"][0] is False and shown["rust"][0] is False and shown["php"][1]["data"] == shown["rust"][1]["data"]
      and shown["rust"][1]["data"]["request_id"] == ORIGIN and shown["rust"][1]["data"]["status"] == "succeeded")

print("== pages, filters and argument types")
both("page 1: limit 5, before_id 141", "127.0.10.2", "activity-list", {"limit": 5, "before_id": 141}, False, [140, 139, 138, 137, 136])
both("page 2: before_id 136", "127.0.10.2", "activity-list", {"limit": 5, "before_id": 136}, False, [135, 134, 133, 132, 131])
both("filters AND-ed", "127.0.10.2", "activity-list", {"status": "failed", "caller_node_id": 2, "target_node_id": 1, "before_id": 141}, False, [112, 2])
both("limit as a string", "127.0.10.2", "activity-list", {"limit": "2", "before_id": 141}, False, [140, 139])
both("limit as true (http_build_query: 1)", "127.0.10.2", "activity-list", {"limit": True, "before_id": 141}, False, [140])
both("limit as 2.0 (PHP string form: 2)", "127.0.10.2", "activity-list", {"limit": 2.0, "before_id": 141}, False, [140, 139])
both("limit null is skipped (default 25)", "127.0.10.2", "activity-list", {"limit": None, "before_id": 141}, False, list(range(140, 115, -1)))
both("no match", "127.0.10.2", "activity-list", {"command": "nope", "before_id": 141}, False, [])
both("undeclared argument", "127.0.10.2", "activity-list", {"limit": 2, "before_id": 141, "foo": "bar"}, False, [140, 139])

print("== errors and access")
both("422 limit 0", "127.0.10.2", "activity-list", {"limit": 0}, True)
both("422 request_id not a UUID", "127.0.10.2", "activity-list", {"request_id": "x"}, True)
both("422 status bogus, limit false (0)", "127.0.10.2", "activity-list", {"status": "bogus", "limit": False}, True)
both("422 status as an array", "127.0.10.2", "activity-list", {"status": ["failed"]}, True)
both("422 limit as an array", "127.0.10.2", "activity-list", {"limit": [1, 2]}, True)
both("422 request_id as an object", "127.0.10.2", "activity-list", {"request_id": {"a": "b"}}, True)
both("200 empty object argument is skipped", "127.0.10.2", "activity-list", {"status": {}, "limit": 1, "before_id": 141}, False, [140])
both("403 peer without access", "127.0.10.3", "activity-list", {"before_id": 141}, True)
both("first list call of the Gateway node", "127.0.10.1", "activity-list", {"limit": 1, "before_id": 141}, False, [140], correlate=True)
for side in ports:
    _, status, body = rpc(side, "127.0.10.9", {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "activity-list", "arguments": {}}})
    check(f"{side}: unknown peer gets the outer HTTP 403", status == 403 and body["error"]["code"] == "peer.identity_unknown")

print("== an invalid activity-show call does not run the list (Rust), from a caller with no list sample yet")
FRESH = "127.0.10.5"
check("127.0.10.5 has no activity:list row on either side yet",
      all(not [r for r in list_rows(side, 0) if r[3] == FRESH] for side in ports))
mark = last_id("rust")
_, _, is_error, body = call("rust", FRESH, "activity-show", {})
check("rust: refused with validation.failed", is_error is True and body["error"]["code"] == "validation.failed")
check("rust: no activity:list audit row from it (a list success here would be this caller's first sample)", list_rows("rust", mark) == [])
mark = last_id("php")
_, _, is_error, body = call("php", FRESH, "activity-show", {})
rows = list_rows("php", mark)
print(f"  divergent php: the same call returns isError {is_error} with {len(body.get('data', []))} listed rows and writes "
      f"{len(rows)} activity:list audit row(s) (PHP's dispatcher serves activity:list)")

print("== input bounds while building the MCP query (divergent: PHP builds and parses the query without this refusal)")
for label, args in (("1001 list elements", {"status": ["x"] * 1001}), ("65 levels of nesting", {"status": json.loads("[" * 65 + '"x"' + "]" * 65)})):
    marks = {side: last_id(side) for side in ports}
    res = {side: call(side, "127.0.10.2", "activity-list", args) for side in ports}
    r = res["rust"]
    check(f"rust {label}: 422 through the list path, with a failed audit row",
          r[2] is True and r[3]["status"] == 422 and "query" in r[3]["error"]["details"]
          and [x[1:3] for x in list_rows("rust", marks["rust"])] == [("failed", "validation.failed")], json.dumps(r[3]["error"]["details"])[:120])
    p = res["php"]
    print(f"  divergent php {label}: isError {p[2]}, {json.dumps(p[3])[:150]}")

print("== warm verified tools/call latency (each reply checked after its timer stops)")
cases = (
    ("list by origin", "activity-list", {"request_id": ORIGIN}, lambda e, b: e is False and [r["id"] for r in b["data"]] == [111, 110]),
    ("list page of 25", "activity-list", {"limit": 25, "before_id": 141}, lambda e, b: e is False and [r["id"] for r in b["data"]] == list(range(140, 115, -1))),
    ("show the found attempt", "activity-show", {"activity": 111}, lambda e, b: e is False and b["data"]["request_id"] == ORIGIN),
    ("list 422", "activity-list", {"limit": 0}, lambda e, b: e is True and b["status"] == 422),
)
for label, tool, args, ok in cases:
    line = []
    for side in ports:
        conn, samples, bad = None, [], 0
        for i in range(20 + timed):
            t = time.perf_counter()
            conn, status, is_error, body = call(side, "127.0.10.2", tool, args, conn)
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
    print(f"  {label:24} " + " | ".join(line) + " ms")
print(f"== mcp list: {fails} unexpected difference(s)")
sys.exit(1 if fails else 0)
