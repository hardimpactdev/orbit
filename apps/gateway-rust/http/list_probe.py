#!/usr/bin/env python3
"""activity:list parity: the same requests to PHP and Rust, then warm timings with every reply checked.

    list_probe.py <php-port> <rust-port> <out-dir> parity|divergent|timing [timed-requests]

Every case sends a fixed, valid X-Orbit-Request-Id (the same on both sides), so the audit rows the probe writes are
the same on both sides too. The first case is the unfiltered first page, before the probe has written anything; every
later page is bounded by before_id=141, the fixture ceiling. Exits 1 on an unexpected difference.
"""
import http.client
import json
import statistics
import sys
import time

php_port, rust_port, out = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
mode = sys.argv[4]
timed = int(sys.argv[5]) if len(sys.argv) > 5 else 200
ORIGIN = "b2000000-0000-4000-8000-000000000110"     # the alert with two attempts, rows 110 and 111
EXCLUDED = "c3000000-0000-4000-8000-000000000120"   # row 120's request id
B = "before_id=141"


def rid(n):
    return f"d4000000-0000-4000-8000-{n:012d}"


# name, peer, query, request id, expected PHP status, expected ids (None: not checked), divergent
CASES = [
    ("first page, unfiltered, default limit 25", "127.0.10.2", "", rid(1), 200, list(range(140, 115, -1)), False),
    ("limit 5", "127.0.10.2", f"{B}&limit=5", rid(2), 200, [140, 139, 138, 137, 136], False),
    ("page 2 after id 136", "127.0.10.2", "before_id=136&limit=5", rid(3), 200, [135, 134, 133, 132, 131], False),
    ("boundary: before the first list fixture", "127.0.10.2", "before_id=101&limit=5", rid(4), 200, [3, 2, 1], False),
    ("boundary: before id 1 is empty", "127.0.10.2", "before_id=1", rid(5), 200, [], False),
    ("limit 200, the maximum", "127.0.10.2", f"{B}&limit=200", rid(6), 200, list(range(140, 100, -1)) + [3, 2, 1], False),
    ("limit +5 is an integer", "127.0.10.2", f"{B}&limit=%2B5", rid(7), 200, [140, 139, 138, 137, 136], False),
    ("discover by originating request_id, distinct HTTP id", "127.0.10.2", f"request_id={ORIGIN}", rid(8), 200, [111, 110], False),
    ("request_id upper case", "127.0.10.2", f"request_id={ORIGIN.upper()}", rid(9), 200, [], False),
    ("own request id excluded from the filter", "127.0.10.2", f"request_id={EXCLUDED}", EXCLUDED, 200, [], False),
    ("own request id excluded from a page", "127.0.10.2", f"before_id=122&limit=3", EXCLUDED, 200, [121, 119, 118], False),
    ("422: limit 0", "127.0.10.2", "limit=0", rid(10), 422, None, False),
    ("422: limit 201", "127.0.10.2", "limit=201", rid(11), 422, None, False),
    ("422: limit abc", "127.0.10.2", "limit=abc", rid(12), 422, None, False),
    ("422: limit empty", "127.0.10.2", "limit=", rid(13), 422, None, False),
    ("422: limit 05", "127.0.10.2", "limit=05", rid(14), 422, None, False),
    ("422: limit array", "127.0.10.2", "limit[]=1", rid(15), 422, None, False),
    ("422: request_id not a UUID", "127.0.10.2", "request_id=not-a-uuid", rid(16), 422, None, False),
    ("422: before_id 0", "127.0.10.2", "before_id=0", rid(17), 422, None, False),
    ("422: several fields", "127.0.10.2", "limit=0&request_id=x&before_id=abc", rid(18), 422, None, False),
    ("403: unknown peer", "127.0.10.9", f"{B}", rid(19), 403, None, False),
    ("403: peer without access", "127.0.10.3", f"{B}", rid(20), 403, None, False),
    ("403 before 422: no access, invalid limit", "127.0.10.3", "limit=0", rid(21), 403, None, False),
    ("as the Gateway node", "127.0.10.1", f"{B}&limit=2", rid(22), 200, [140, 139], False),
    ("422: nested request_id is present, not absent", "127.0.10.2", "request_id[a][b]=x", rid(24), 422, None, False),
    ("422 audit input: sparse append and a 05 key", "127.0.10.2", "limit=0&tag[5]=x&tag[]=y&k[05]=a&k[]=b", rid(25), 422, None, False),
    ("filter status=running", "127.0.10.2", f"{B}&status=running", rid(30), 200, [110, 3], False),
    ("filter status=failed", "127.0.10.2", f"{B}&status=failed", rid(31), 200, [140, 133, 126, 125, 119, 112, 105, 2], False),
    ("filter command", "127.0.10.2", f"{B}&command=operation:overdue-alert", rid(32), 200, [111, 110, 1], False),
    ("filter caller_node_id=1", "127.0.10.2", f"{B}&caller_node_id=1", rid(33), 200,
     [138, 135, 132, 129, 126, 123, 120, 117, 114, 111, 108, 105, 102], False),
    ("filter target_node_id=1", "127.0.10.2", f"{B}&target_node_id=1", rid(34), 200, [140, 136, 132, 128, 124, 120, 116, 112, 108, 104, 2], False),
    ("filters AND-ed: failed, caller 2, target 1", "127.0.10.2", f"{B}&status=failed&caller_node_id=2&target_node_id=1", rid(35), 200, [112, 2], False),
    ("filtered page 1: succeeded, caller 3, limit 3", "127.0.10.2", f"{B}&status=succeeded&caller_node_id=3&limit=3", rid(36), 200, [137, 134, 131], False),
    ("filtered page boundary: before_id=125", "127.0.10.2", "before_id=125&status=succeeded&caller_node_id=3&limit=3", rid(37), 200, [122, 116, 113], False),
    ("origin request_id and status=running", "127.0.10.2", f"request_id={ORIGIN}&status=running", rid(38), 200, [110], False),
    ("filter with no match", "127.0.10.2", f"{B}&command=nope", rid(39), 200, [], False),
    ("422: status bogus", "127.0.10.2", "status=bogus", rid(40), 422, None, False),
    ("422: status empty", "127.0.10.2", "status=", rid(41), 422, None, False),
    ("422: status array", "127.0.10.2", "status[]=failed", rid(42), 422, None, False),
    ("422: command empty", "127.0.10.2", "command=", rid(43), 422, None, False),
    ("422: command of 256 characters", "127.0.10.2", "command=" + "x" * 256, rid(44), 422, None, False),
    ("422: command array", "127.0.10.2", "command[]=x", rid(45), 422, None, False),
    ("422: caller_node_id 0", "127.0.10.2", "caller_node_id=0", rid(46), 422, None, False),
    ("422: caller_node_id abc", "127.0.10.2", "caller_node_id=abc", rid(47), 422, None, False),
    ("422: target_node_id -1", "127.0.10.2", "target_node_id=-1", rid(48), 422, None, False),
    ("422: every field invalid (message order)", "127.0.10.2",
     "target_node_id=x&caller_node_id=0&command=&status=no&before_id=0&request_id=x&limit=0", rid(49), 422, None, False),
    ("beyond max_input_nesting_level (65 levels)", "127.0.10.2", f"{B}&limit=2&deep" + "[a]" * 65 + "=1", rid(26), 200, None, True),
]
CASES = [c for c in CASES if c[6] == (mode == "divergent")] if mode in ("parity", "divergent") else []


def get(port, peer, query, request_id, conn=None):
    conn = conn or http.client.HTTPConnection("127.0.0.1", port, timeout=10, source_address=(peer, 0))
    conn.request("GET", "/api/v1/activities" + (f"?{query}" if query else ""), headers={"Accept": "application/json", "X-Orbit-Request-Id": request_id})
    r = conn.getresponse()
    return conn, r.status, r.getheader("X-Orbit-Request-Id"), json.loads(r.read())


fails = 0
seen = {"php": [], "rust": []}
for name, peer, query, request_id, want, ids, divergent in CASES:
    _, ps, ph, pb = get(php_port, peer, query, request_id)
    _, rs, rh, rb = get(rust_port, peer, query, request_id)
    seen["php"].append(ph)
    seen["rust"].append(rh)
    if divergent:
        print(f"  divergent {name}: php {ps} with {len(pb.get('data', []))} rows; rust {rs} {rb.get('error', {}).get('code')} "
              f"{json.dumps(rb.get('error', {}).get('details'))[:160]}")
        if not (ps == 200 and rs == 422 and rb.get("error", {}).get("code") == "validation.failed"):
            print("  FAIL not the recorded divergence")
            fails += 1
        continue
    problems = []
    if ps != want:
        problems.append(f"php status {ps}")
    if rs != ps:
        problems.append(f"rust status {rs}")
    if ph != request_id or rh != request_id:
        problems.append(f"request id header php {ph} rust {rh}")
    if pb != rb:
        problems.append("body differs")
    if ids is not None and [row["id"] for row in pb.get("data", [])] != ids:
        problems.append(f"php ids {[row['id'] for row in pb.get('data', [])]}")
    print(f"  {'ok  ' if not problems else 'FAIL'} {name}: {ps}" + (f" ids {ids[:6]}{'…' if ids and len(ids) > 6 else ''}" if ids else "")
          + ("" if not problems else " — " + "; ".join(problems)))
    if problems and pb != rb:
        print("    php ", json.dumps(pb)[:500])
        print("    rust", json.dumps(rb)[:500])
    fails += 1 if problems else 0
    if name.startswith("discover"):
        found = [(row["id"], row["status"]) for row in rb.get("data", [])]
        print(f"    a client finds Activity ids {found} for origin {ORIGIN}; meta.request_id {rb['meta']['request_id']} is the read's own")
    if name.startswith("422: several") or name.startswith("422: every"):
        print(f"    details: {json.dumps(pb['error']['details'])}")
if mode != "timing":
    json.dump(seen, open(f"{out}/response-ids-{mode}.json", "w"))
    print(f"== list {mode}: {fails} unexpected difference(s)")
    sys.exit(1 if fails else 0)

print("== warm latency, keep-alive, sequential (ms per request); each reply checked after its timer stops")
timings = {}
for label, peer, query, check in (
        ("page of 25 (before_id=141)", "127.0.10.2", f"{B}&limit=25", lambda s, b: s == 200 and [r["id"] for r in b["data"]] == list(range(140, 115, -1))),
        ("request_id filter", "127.0.10.2", f"request_id={ORIGIN}", lambda s, b: s == 200 and [r["id"] for r in b["data"]] == [111, 110]),
        ("filters AND-ed (3 filters)", "127.0.10.2", f"{B}&status=failed&caller_node_id=2&target_node_id=1",
         lambda s, b: s == 200 and [r["id"] for r in b["data"]] == [112, 2]),
        ("422 invalid limit", "127.0.10.2", "limit=0", lambda s, b: s == 422 and b["error"]["code"] == "validation.failed"),
        ("403 no access", "127.0.10.3", B, lambda s, b: s == 403 and b["error"]["code"] == "node_access.required")):
    for side, port in (("php", php_port), ("rust", rust_port)):
        conn, samples, bad = None, [], 0
        for i in range(20 + timed):
            t = time.perf_counter()
            conn, status, _, body = get(port, peer, query, rid(1000 + i), conn)
            elapsed = (time.perf_counter() - t) * 1000
            if not check(status, body):
                bad += 1
            elif i >= 20:
                samples.append(elapsed)
        samples.sort()
        if bad:
            print(f"  FAIL {side} {label}: {bad} replies did not match")
            fails += 1
            continue
        timings[f"{side} {label}"] = {"median": round(statistics.median(samples), 3), "p95": round(samples[int(len(samples) * 0.95)], 3)}
        print(f"  {side:4} {label:28} median {timings[f'{side} {label}']['median']:7.3f}  p95 {timings[f'{side} {label}']['p95']:7.3f}")
json.dump(timings, open(f"{out}/list-timings.json", "w"), indent=1)
print(f"== list: {fails} unexpected difference(s)")
sys.exit(1 if fails else 0)
