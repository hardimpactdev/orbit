#!/usr/bin/env python3
"""Records one MCP exchange sequence for activity-show against a server's /mcp.

    mcp_probe.py <port> <out.json>

Each step records the HTTP status, the headers that matter, and the parsed JSON-RPC body (SSE `data:` lines
unwrapped). Tool results whose text is JSON are parsed too, so two recordings compare structurally.
"""
import http.client
import json
import sys

port, out = int(sys.argv[1]), sys.argv[2]
SENT_ID = "0d3c2b1a-9f8e-4d7c-8b6a-5f4e3d2c1b0a"
HEADERS = ["content-type", "mcp-session-id", "x-orbit-request-id", "mcp-protocol-version"]


def post(peer, payload, session=None, rid=SENT_ID, raw=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15, source_address=(peer, 0))
    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    if session:
        headers["Mcp-Session-Id"] = session
    if rid:
        headers["X-Orbit-Request-Id"] = rid
    conn.request("POST", "/mcp", body=raw if raw is not None else json.dumps(payload), headers=headers)
    r = conn.getresponse()
    text = r.read().decode(errors="replace")
    seen = {h: r.getheader(h) for h in HEADERS if r.getheader(h) is not None}
    body = text
    if text.startswith("event:") or text.startswith("data:"):
        text = "\n".join(line[5:].strip() for line in text.splitlines() if line.startswith("data:"))
    try:
        body = json.loads(text) if text.strip() else None
    except ValueError:
        pass
    if isinstance(body, dict):
        for item in (body.get("result") or {}).get("content", []) if isinstance(body.get("result"), dict) else []:
            if item.get("type") == "text":
                try:
                    item["text_json"] = json.loads(item["text"])
                except ValueError:
                    pass
    return {"status": r.status, "headers": seen, "body": body}


def call(peer, args, session, id_=3):
    return post(peer, {"jsonrpc": "2.0", "id": id_, "method": "tools/call", "params": {"name": "activity-show", "arguments": args}}, session)


steps = {}
init = post("127.0.10.2", {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
    "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "spike-probe", "version": "0"}}})
steps["initialize"] = init
session = init["headers"].get("mcp-session-id")
for version in ("2025-03-26", "2026-07-28", "1999-01-01"):
    steps[f"initialize {version}"] = post("127.0.10.2", {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "spike-probe", "version": "0"}}})
steps["notifications/initialized"] = post("127.0.10.2", {"jsonrpc": "2.0", "method": "notifications/initialized"}, session)
listed = post("127.0.10.2", {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, session)
tools = ((listed.get("body") or {}).get("result") or {}).get("tools", [])
steps["tools/list activity-show entry"] = {"status": listed["status"], "headers": listed["headers"],
                                           "entry": next((t for t in tools if t.get("name") == "activity-show"), None),
                                           "tool_count": len(tools)}
steps["call ok: id 2 (protected row)"] = call("127.0.10.2", {"activity": 2}, session)
steps["call ok: id as string '1'"] = call("127.0.10.2", {"activity": "1"}, session)
steps["call 404: missing row"] = call("127.0.10.2", {"activity": 999}, session)
steps["call 404: non-numeric"] = call("127.0.10.2", {"activity": "abc"}, session)
steps["call: non-scalar argument"] = call("127.0.10.2", {"activity": [1]}, session)
steps["call: argument missing"] = call("127.0.10.2", {}, session)
steps["call 403: peer without access"] = call("127.0.10.3", {"activity": 1}, session)
steps["call 404 before access: peer without access, missing"] = call("127.0.10.3", {"activity": 999}, session)
steps["call as the Gateway node"] = call("127.0.10.1", {"activity": 1}, session)
steps["unknown peer at /mcp"] = call("127.0.10.9", {"activity": 1}, session)
steps["inactive peer at /mcp"] = call("127.0.10.4", {"activity": 1}, session)
steps["call without a session header"] = call("127.0.10.2", {"activity": 1}, None)
steps["unknown tool"] = post("127.0.10.2", {"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "no-such-tool", "arguments": {}}}, session)
steps["unknown method"] = post("127.0.10.2", {"jsonrpc": "2.0", "id": 10, "method": "no/such"}, session)
steps["malformed JSON"] = post("127.0.10.2", None, session, raw="{not json")
if len(sys.argv) > 3:
    # Warm latency of tools/call on one kept-open connection: a found row, a 403 and a 404.
    import statistics
    import time
    timings = {}
    def verified(label, raw):
        """The reply names the expected fixture row (200) or carries the inner 403/404 envelope as a tool error."""
        result = json.loads(raw).get("result") or {}
        inner = json.loads(result["content"][0]["text"])
        if label == "200":
            return result.get("isError") is False and inner.get("data", {}).get("id") == 2
        code = {"403": "node_access.required", "404": "http.404"}[label]
        return result.get("isError") is True and inner.get("status") == int(label) and inner.get("error", {}).get("code") == code

    mismatches = 0
    for label, peer, args in (("200", "127.0.10.2", {"activity": 2}), ("403", "127.0.10.3", {"activity": 1}), ("404", "127.0.10.2", {"activity": 999})):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15, source_address=(peer, 0))
        body = json.dumps({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "activity-show", "arguments": args}})
        samples = []
        for i in range(20 + int(sys.argv[3])):
            t = time.perf_counter()
            conn.request("POST", "/mcp", body=body, headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
            r = conn.getresponse()
            raw = r.read()
            elapsed = (time.perf_counter() - t) * 1000
            # Checked after the timer stops: MCP answers HTTP 200 for a tool error too.
            if r.status != 200 or not verified(label, raw):
                mismatches += 1
                continue
            if i >= 20:
                samples.append(elapsed)
        samples.sort()
        timings[label] = {"median": round(statistics.median(samples), 3), "p95": round(samples[int(len(samples) * 0.95)], 3)}
    timings["verified_mismatches"] = mismatches
    steps["_timings"] = {"status": 0, "body": timings}
json.dump(steps, open(out, "w"), indent=1)
for name, step in steps.items():
    body = step.get("body") if "body" in step else step.get("entry")
    print(f"  {name}: HTTP {step['status']} {json.dumps(body)[:160]}")
if steps.get("_timings", {}).get("body", {}).get("verified_mismatches"):
    print(f"FAIL: {steps['_timings']['body']['verified_mismatches']} timed replies did not match the expected result")
    sys.exit(1)
