#!/usr/bin/env python3
"""activity:show parity probe: the same requests to the PHP (FrankenPHP + Octane) and laravel-rust servers.

    probe.py <php-port> <rust-port> <out-dir> [timed-requests] [all|parity|timing]

Each case connects from a loopback alias (127.0.10.x), which the fixtures register as a Node's wireguard_ip, so both
servers see the same peer address. Prints one line per check and exits 1 on a difference. Then times warm keep-alive
requests per case and server, and calls the PHP MCP tool activity-show once.
"""
import http.client
import json
import re
import statistics
import sys
import time

php_port, rust_port, out = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
timed = int(sys.argv[4]) if len(sys.argv) > 4 else 200
mode = sys.argv[5] if len(sys.argv) > 5 else "all"
UUID = re.compile(r"\A[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z", re.I)
SENT_ID = "0d3c2b1a-9f8e-4d7c-8b6a-5f4e3d2c1b0a"

CASES = [
    # name, peer, activity, sent request id, expected status
    ("success: ordinary row, peer with an access edge", "127.0.10.2", "1", SENT_ID, 200),
    ("success: protected and nested values, sanitized", "127.0.10.2", "2", SENT_ID, 200),
    ("success: no properties", "127.0.10.2", "3", SENT_ID, 200),
    ("success: the Gateway node itself", "127.0.10.1", "1", SENT_ID, 200),
    ("success: the remembered serving host", "127.0.10.5", "1", SENT_ID, 200),
    ("permission: unknown peer address", "127.0.10.9", "1", SENT_ID, 403),
    ("permission: peer whose Node is not active", "127.0.10.4", "1", SENT_ID, 403),
    ("permission: active peer without node access", "127.0.10.3", "1", SENT_ID, 403),
    ("missing: peer without access, missing row (binding before access)", "127.0.10.3", "999", SENT_ID, 404),
    ("missing: peer with access, missing row", "127.0.10.2", "999", SENT_ID, 404),
    ("missing: non-numeric id", "127.0.10.2", "abc", SENT_ID, 404),
    ("permission: unknown peer, missing row (identity before binding)", "127.0.10.9", "999", SENT_ID, 403),
    ("request id: invalid header replaced", "127.0.10.2", "1", "not-a-uuid", 200),
    ("request id: none sent", "127.0.10.2", "1", None, 200),
    ("permission: no access, with query input (always audited)", "127.0.10.3",
     "1?note=Bearer+abcdefgh12345&x.y=%201%20&api_token=t&blank=", SENT_ID, 403),
]


def get(port, peer, activity, rid, conn=None):
    conn = conn or http.client.HTTPConnection("127.0.0.1", port, timeout=10, source_address=(peer, 0))
    headers = {"Accept": "application/json"}
    if rid is not None:
        headers["X-Orbit-Request-Id"] = rid
    conn.request("GET", f"/api/v1/activities/{activity}", headers=headers)
    r = conn.getresponse()
    body = r.read()
    return conn, r.status, r.getheader("X-Orbit-Request-Id"), body


def normalize(body, rid_header, sent):
    data = json.loads(body)
    generated = sent is None or not UUID.match(sent)
    if generated and isinstance(data.get("meta"), dict) and data["meta"].get("request_id") == rid_header:
        data["meta"]["request_id"] = "<generated, echoed in header>"
    return data


fails = 0
report = []
seen_ids = {"php": [], "rust": []}
for name, peer, activity, rid, want in (CASES if mode in ("all", "parity") else []):
    results = {}
    for side, port in (("php", php_port), ("rust", rust_port)):
        _, status, header, body = get(port, peer, activity, rid)
        results[side] = (status, header, body)
        seen_ids[side].append(header)
    (ps, ph, pb), (rs, rh, rb) = results["php"], results["rust"]
    problems = []
    if ps != want:
        problems.append(f"php status {ps}")
    if rs != ps:
        problems.append(f"status php {ps} rust {rs}")
    for side, h in (("php", ph), ("rust", rh)):
        if h is None or not UUID.match(h):
            problems.append(f"{side} X-Orbit-Request-Id {h!r}")
        elif rid is not None and UUID.match(rid) and h != rid:
            problems.append(f"{side} did not keep the sent request id")
        elif (rid is None or not UUID.match(rid)) and h == rid:
            problems.append(f"{side} kept an invalid request id")
    try:
        pn, rn = normalize(pb, ph, rid), normalize(rb, rh, rid)
        if pn != rn:
            problems.append("body differs")
    except ValueError:
        pn, rn = pb.decode(errors="replace"), rb.decode(errors="replace")
        problems.append("non-JSON body")
    ok = not problems
    fails += 0 if ok else 1
    print(f"  {'ok  ' if ok else 'FAIL'} {name}: {ps}" + ("" if ok else " — " + "; ".join(problems)))
    report.append({"case": name, "php": {"status": ps, "body": pn}, "rust": {"status": rs, "body": rn}, "ok": ok})
if mode in ("all", "parity"):
    json.dump(report, open(f"{out}/parity.json", "w"), indent=1)
    json.dump(seen_ids, open(f"{out}/response-ids.json", "w"))
if mode == "parity":
    print(f"== parity: {fails} differing case(s)")
    sys.exit(1 if fails else 0)

print("== warm latency, keep-alive, sequential (ms per request)")
timings = {}
for name, peer, activity, want in (("200 protected row", "127.0.10.2", "2", 200), ("403 no access", "127.0.10.3", "1", 403),
                                   ("404 missing", "127.0.10.2", "999", 404)):
    for side, port in (("php", php_port), ("rust", rust_port)):
        conn = None
        for _ in range(20):
            conn, status, _, _ = get(port, peer, activity, SENT_ID, conn)
        samples = []
        for _ in range(timed):
            t = time.perf_counter()
            conn, status, _, _ = get(port, peer, activity, SENT_ID, conn)
            samples.append((time.perf_counter() - t) * 1000)
            assert status == want, (side, name, status)
        conn.close()
        samples.sort()
        timings[f"{side} {name}"] = {"median": round(statistics.median(samples), 3), "p95": round(samples[int(len(samples) * 0.95)], 3), "n": timed}
        print(f"  {side:4} {name:18} median {timings[f'{side} {name}']['median']:7.3f}  p95 {timings[f'{side} {name}']['p95']:7.3f}")
json.dump(timings, open(f"{out}/timings.json", "w"), indent=1)
if mode == "timing":
    sys.exit(0)

print("== MCP (PHP only): tools/call activity-show over /mcp, compared with the HTTP body")
try:
    conn = http.client.HTTPConnection("127.0.0.1", php_port, timeout=10, source_address=("127.0.10.2", 0))
    base = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}

    def rpc(payload, headers):
        conn.request("POST", "/mcp", body=json.dumps(payload), headers=headers)
        r = conn.getresponse()
        raw = r.read().decode()
        if raw.startswith("event:") or raw.startswith("data:"):
            raw = "\n".join(line[5:].strip() for line in raw.splitlines() if line.startswith("data:"))
        return r.status, r.getheader("Mcp-Session-Id"), json.loads(raw) if raw else None

    status, session, init = rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "spike-probe", "version": "0"}}}, base)
    headers = dict(base, **({"Mcp-Session-Id": session} if session else {}))
    rpc({"jsonrpc": "2.0", "method": "notifications/initialized"}, headers)
    status, _, called = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                             "params": {"name": "activity-show", "arguments": {"activity": 2}}}, headers)
    content = (called or {}).get("result", {}).get("content", [])
    text = next((c.get("text") for c in content if c.get("type") == "text"), None)
    tool_body = json.loads(text) if text else called
    _, _, _, http_body = get(php_port, "127.0.10.2", "2", SENT_ID)
    http_data = json.loads(http_body)["data"]
    tool_data = tool_body.get("data") if isinstance(tool_body, dict) else None
    same = tool_data == http_data
    print(f"  {'ok  ' if same else 'DIFF'} PHP MCP tool data equals PHP HTTP data (status {status})")
    if not same:
        print("  tool reply:", json.dumps(called)[:400])
    json.dump({"initialize": init, "tools_call": called}, open(f"{out}/mcp.json", "w"), indent=1)
except Exception as e:  # noqa: BLE001 - the probe reports, it does not hide
    print(f"  MCP probe error: {e!r}")

print(f"== parity: {fails} differing case(s)")
sys.exit(1 if fails else 0)
