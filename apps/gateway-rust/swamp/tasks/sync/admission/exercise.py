"""Compare sync admission through the ordinary Gateway and its MCP dispatcher."""
import collections
import http.client
import json
from pathlib import Path
import sqlite3
import sys
import time
from uuid import uuid4

capture, address, leg = sys.argv[1:]
capture = Path(capture)
fixture = json.loads((capture / "tasks-fixture.json").read_text())
groups = fixture["groups"]
db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)


def post(path, body, request_id, key=None, peer=None):
    connection = http.client.HTTPConnection(
        address, 18080, timeout=16, source_address=(peer, 0) if peer else None
    )
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "X-Orbit-Request-Id": request_id,
    }
    if key:
        headers["Idempotency-Key"] = key
    try:
        connection.request("POST", path, body, headers)
        reply = connection.getresponse()
        raw = reply.read()
        return reply.status, json.loads(raw), time.time_ns() // 1000
    finally:
        connection.close()


def sync(group, body, status, code=None, *, mcp=False, peer=None, key=None):
    request = str(uuid4())
    if mcp:
        payload = {"jsonrpc": "2.0", "id": 13, "method": "tools/call",
                   "params": {"name": "task-sync", "arguments": {"task": group, "Idempotency-Key": key}}}
        transport, reply, _ = post("/mcp", json.dumps(payload), request)
        assert transport == 200 and "result" in reply, reply.get("error", {}).get("code")
        assert bool(reply["result"].get("isError")) == (code is not None)
        reply = json.loads(reply["result"]["content"][0]["text"])
        request = reply.get("meta", {}).get("request_id", request)
    else:
        response, reply, completed = post(f"/api/v1/tasks/{group}/sync", body, request, key, peer)
        assert response == status, (leg, group, response, status, reply.get("error", {}).get("code"))
    if code:
        assert reply["error"]["code"] == code, (leg, code, reply.get("error", {}).get("code"))
    expected = [("failed" if code else "succeeded", code)]
    for _ in range(80):
        events = db.execute(
            "select status,error_code from activity_log where command='task:sync' and request_id=?",
            (request,),
        ).fetchall()
        if events == expected:
            break
        time.sleep(0.05)
    assert events == expected, (leg, expected, events)
    return (None if mcp else completed), reply



def frames(directory):
    identity = json.loads((directory / "identity.json").read_text())
    output = []
    publishers = collections.Counter()
    if directory.name == "rust":
        publishers.update(tuple(json.loads(line)) for line in
                          (capture / "rust-publishers").read_text().splitlines())
    for line in (directory / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        payload = json.loads(frame["data"])
        data = payload["data"]
        event = frame["event"]
        publisher_key = ("orbit", event, payload["id"], data.get("sequence"))
        if event.startswith("activity.") and data["request_id"] == identity["request"]:
            data.update(id=0, request_id="request", occurred_at="timestamp",
                        duration_ms=None if data["duration_ms"] is None else 0)
        elif event == "operation.created" and payload["id"] == identity["operation"]:
            data.update(id=0, target_id=0)
        else:
            continue
        assert frame["channel"] == "private-orbit"
        if directory.name == "rust":
            assert frame["received_us"] >= identity["response_complete_us"], event
            assert publishers[publisher_key] > 0, publisher_key
            publishers[publisher_key] -= 1
        payload.update(id=0, at="timestamp")
        output.append((event, payload))
    assert collections.Counter(event for event, _ in output) == {
        "operation.created": 1, "activity.created": 1, "activity.updated": 1
    }, output
    assert [event for event, _ in output] == [
        "activity.created", "operation.created", "activity.updated"
    ], output
    return output

if leg == "outage":
    sync(groups["empty"], "{}", 503, "tasks.gateway_unavailable", key="sync-outage")
elif leg == "switchback":
    sync(groups["empty"], "{}", 409, "tasks.no_workspace", key="sync-switchback")
    group = groups["rust"]
    original = json.loads((capture / "rust" / "identity.json").read_text())["operation"]
    _, replay = sync(group, "{}", 202, key=f"sync-{group}")
    assert replay["data"]["id"] == original
elif leg in {"php", "rust"}:
    if leg == "rust":
        group = groups["php"]
        original = json.loads((capture / "php" / "identity.json").read_text())["operation"]
        _, replay = sync(group, "{}", 202, key=f"sync-{group}")
        assert replay["data"]["id"] == original
    group = groups[leg]
    completed, first = sync(group, "{}", 202, key=f"sync-{group}")
    request = first["meta"]["request_id"]
    _, replay = sync(group, "{}", 202, mcp=True, key=f"sync-{group}")
    operation = first["data"]["id"]
    assert replay["operation"]["id"] == operation
    assert replay["poll"]["tool"] == "operation-show"
    assert first["data"]["kind"] == "tasks.sync"
    assert first["data"]["status"] == "queued"
    assert db.execute("select count(*) from operations where kind='tasks.sync' and target_id=?", (group,)).fetchone() == (1,)
    sync(group, '{"unsupported":true}', 422, "validation.failed", key="sync-invalid")
    sync(group, "{}", 403, "peer.identity_unknown", peer="127.0.0.1", key="sync-denied")
    sync(group, "{}", 403, "peer.identity_unknown", peer="127.0.0.2", key="sync-inactive")
    sync(group, "{}", 403, "node_access.required", peer="127.0.0.3", key="sync-no-access")
    sync(groups["empty"], "[]", 409, "tasks.no_workspace", key="sync-empty")
    (capture / leg / "identity.json").write_text(json.dumps({"request": request, "operation": operation,
                "response_complete_us": completed}))
    print(f"sync-{leg}=accepted http=202 mcp=replayed activity=one")


if leg == "compare":
    assert frames(capture / "php") == frames(capture / "rust"), "Reverb admission payload mismatch"
    print("sync-reverb=matched")
