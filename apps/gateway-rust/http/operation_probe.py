#!/usr/bin/env python3
"""operation:show parity: the same requests to PHP and Rust on the synthetic Operation fixtures.

    operation_probe.py <php-port> <rust-port> <out-dir> parity|timing [timed-requests]

Every case sends a fixed, valid X-Orbit-Request-Id (the same on both sides), so the audit rows match too. Exits 1 on an
unexpected difference.
"""
import http.client
import json
import statistics
import sys
import time

php_port, rust_port, out, mode = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
timed = int(sys.argv[5]) if len(sys.argv) > 5 else 200


def rid(n):
    return f"e5000000-0000-4000-8000-{n:012d}"


# name, peer, operation (path segment and query), request id, expected PHP status
CASES = [
    ("200 node-6 Operation, caller with a Gateway edge", "127.0.10.2", "10", rid(1), 200),
    ("200 node-6 Operation, caller with an edge to node 6 only", "127.0.10.7", "10", rid(2), 200),
    ("200 node-6 Operation, the Gateway node", "127.0.10.1", "10", rid(3), 200),
    ("403 node-6 Operation, caller without edges", "127.0.10.3", "10", rid(4), 403),
    ("403 node-6 Operation, node 6 itself (no edge to itself)", "127.0.10.6", "10", rid(5), 403),
    ("200 Gateway-fallback Operation, caller with a Gateway edge", "127.0.10.2", "11", rid(6), 200),
    ("403 Gateway-fallback Operation, caller with an edge to node 6 only", "127.0.10.7", "11", rid(7), 403),
    ("403 Gateway-fallback Operation, caller without edges", "127.0.10.3", "11", rid(8), 403),
    ("200 Gateway-fallback Operation, the serving host", "127.0.10.5", "11", rid(9), 200),
    ("403 inactive-node Operation, caller with an edge to node 6 only", "127.0.10.7", "16", rid(10), 403),
    ("200 inactive-node Operation, caller with a Gateway edge", "127.0.10.2", "16", rid(11), 200),
    ("200 waiting with a hold, caller_node_id of no Node", "127.0.10.2", "12", rid(12), 200),
    ("200 failed with stderr_recorded", "127.0.10.2", "13", rid(13), 200),
    ("200 timed out (no stderr_recorded key), cancel requested", "127.0.10.2", "14", rid(14), 200),
    ("200 queued, never started", "127.0.10.2", "17", rid(15), 200),
    ("200 leading zeros bind the same Operation", "127.0.10.2", "010", rid(16), 200),
    ("200 historical Conn launch", "127.0.10.2", "15", rid(17), 200),
    ("404 missing", "127.0.10.2", "999", rid(18), 404),
    ("404 before access: caller without edges, missing", "127.0.10.3", "999", rid(19), 404),
    ("403 unknown peer", "127.0.10.9", "10", rid(20), 403),
    ("404 non-numeric: no route, so no peer check and no audit", "127.0.10.9", "abc", rid(21), 404),
    ("200 after_sequence=0 is valid and unused", "127.0.10.2", "10?after_sequence=0", rid(22), 200),
    ("422 after_sequence=-1", "127.0.10.2", "10?after_sequence=-1", rid(23), 422),
    ("422 after_sequence=x", "127.0.10.2", "10?after_sequence=x", rid(24), 422),
    ("422 after_sequence empty", "127.0.10.2", "10?after_sequence=", rid(25), 422),
    ("403 before 422: caller without edges, invalid after_sequence", "127.0.10.3", "10?after_sequence=x", rid(26), 403),
]


def get(port, peer, target, request_id, conn=None):
    conn = conn or http.client.HTTPConnection("127.0.0.1", port, timeout=10, source_address=(peer, 0))
    conn.request("GET", f"/api/v1/operations/{target}", headers={"Accept": "application/json", "X-Orbit-Request-Id": request_id})
    r = conn.getresponse()
    return conn, r.status, r.getheader("X-Orbit-Request-Id"), json.loads(r.read())


fails = 0
if mode == "parity":
    seen = {"php": [], "rust": []}
    for name, peer, target, request_id, want in CASES:
        _, ps, ph, pb = get(php_port, peer, target, request_id)
        _, rs, rh, rb = get(rust_port, peer, target, request_id)
        seen["php"].append(ph)
        seen["rust"].append(rh)
        problems = []
        if ps != want:
            problems.append(f"php status {ps}")
        if rs != ps:
            problems.append(f"rust status {rs}")
        if ph != request_id or rh != request_id:
            problems.append(f"request id header php {ph} rust {rh}")
        if target == "15" and (pb.get("data", {}).get("id"), pb.get("data", {}).get("kind")) != (15, "conn.launch"):
            problems.append("historical Operation id or kind differs")
        if pb != rb:
            problems.append("body differs")
        print(f"  {'ok  ' if not problems else 'FAIL'} {name}: {ps}" + ("" if not problems else " — " + "; ".join(problems)))
        if problems:
            print("    php ", json.dumps(pb)[:700])
            print("    rust", json.dumps(rb)[:700])
        fails += 1 if problems else 0
        if target == "10" and ps == 200 and name.startswith("200 node-6 Operation, caller with a Gateway"):
            d = pb["data"]
            print(f"    input kept: {sorted(d['input'])}; result {json.dumps(d['result'])}; steps {[s['name'] for s in d['steps']]}")
        if target == "11" and ps == 200 and "Gateway edge" in name:
            d = pb["data"]
            print(f"    poll {d['poll_after_seconds']}, current step times {d['current_step_started_at']} / {d['current_step_observed_at']}, "
                  f"caller {d['caller_node_id']} {d['caller_node_name']}, overdue {d['overdue_since']}")
        if ps == 403 and "error" in pb:
            print(f"    {pb['error']['code']}: serving {json.dumps(pb['error']['details'].get('serving_node')) if isinstance(pb['error']['details'], dict) else '-'}")
    json.dump(seen, open(f"{out}/response-ids.json", "w"))
    print(f"== operation parity: {fails} unexpected difference(s) in {len(CASES)} cases")
    sys.exit(1 if fails else 0)

print("== warm latency, keep-alive, sequential (ms per request); each reply checked after its timer stops")
for label, peer, target, ok in (
        ("200 node-6 Operation (boundary input)", "127.0.10.2", "10", lambda s, b: s == 200 and b["data"]["id"] == 10 and "multibyte_512" in b["data"]["input"]),
        ("200 Gateway-fallback Operation", "127.0.10.2", "11", lambda s, b: s == 200 and b["data"]["id"] == 11 and b["data"]["current_step_started_at"] == "2026-12-01T05:30:00Z"),
        ("403 caller without edges", "127.0.10.3", "10", lambda s, b: s == 403 and b["error"]["code"] == "node_access.required"),
        ("404 missing", "127.0.10.2", "999", lambda s, b: s == 404 and b["error"]["code"] == "http.404")):
    line = []
    for side, port in (("php", php_port), ("rust", rust_port)):
        conn, samples, bad = None, [], 0
        for i in range(20 + timed):
            t = time.perf_counter()
            conn, status, _, body = get(port, peer, target, rid(1000 + i), conn)
            elapsed = (time.perf_counter() - t) * 1000
            if not ok(status, body):
                bad += 1
            elif i >= 20:
                samples.append(elapsed)
        if bad:
            print(f"  FAIL {side} {label}: {bad} replies did not match")
            fails += 1
            continue
        samples.sort()
        line.append(f"{side} median {statistics.median(samples):.3f} p95 {samples[int(len(samples) * 0.95)]:.3f}")
    print(f"  {label:38} " + " | ".join(line) + " ms")
print(f"== operation timing: {fails} unexpected difference(s)")
sys.exit(1 if fails else 0)
