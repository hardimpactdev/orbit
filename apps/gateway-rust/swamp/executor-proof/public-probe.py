"""Exercise the bodyless diagnostic through PHP HTTP and MCP."""

import json
import os
import sqlite3
import sys
import time
from http.client import HTTPConnection
from pathlib import Path


def require(condition, label):
    if not condition:
        raise RuntimeError(label)


def request(path, body=None, key=None):
    connection = HTTPConnection("127.0.0.1", 18431, timeout=15)
    headers = {"Accept": "application/json, text/event-stream"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if key is not None:
        headers["Idempotency-Key"] = key
    try:
        connection.request("POST", path, body=body, headers=headers)
        response = connection.getresponse()
        return response.status, json.load(response)
    finally:
        connection.close()


def run(root):
    db = sqlite3.connect(os.environ["DB_DATABASE"])
    target = db.execute("select id from nodes where name='target'").fetchone()[0]
    start = db.execute("select coalesce(max(id), 0) from activity_log").fetchone()[0]
    path = f"/api/v1/nodes/{target}/executor/proof"
    results = []
    for surface in ("http", "mcp"):
        if surface == "http":
            status, reply = request(path, key="replay deliberately ignored")
        else:
            status, frame = request("/mcp", json.dumps({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "node-executor-proof", "arguments": {"node": target}},
            }).encode())
            require(isinstance(frame, dict), "MCP reply was not an object")
            tool = frame.get("result")
            require(status == 200 and isinstance(tool, dict) and not tool.get("isError"),
                    f"MCP proof failed with HTTP {status}, RPC code {(frame.get('error') or {}).get('code')}")
            reply = json.loads(tool["content"][0]["text"])
        require(isinstance(reply, dict), f"{surface} proof reply was not an object")
        data = reply.get("data") or {}
        code = (reply.get("error") or {}).get("code") if isinstance(reply.get("error"), dict) else None
        require(isinstance(data, dict), f"{surface} proof data was not an object")
        require(status == 200 and data.get("status") == "succeeded",
                f"{surface} executor no-op returned HTTP {status}, code {data.get('error_code') or code}")
        operation = reply["data"]["id"]
        result = reply["data"]["result"]
        require(result["operation"] == str(operation) and result["target"] == str(target)
                and result["action"] == "proof.noop", "signed executor receipt binding")
        stored = db.execute("select executor_result, result, state, idempotency_key from operations where id=?", (operation,)).fetchone()
        require(json.loads(stored[0]) == result == json.loads(stored[1]) and stored[3] is None, "durable first unkeyed receipt")
        state = json.loads(stored[2])
        owner = state.get("executor_proof_owner", "php") if isinstance(state, dict) else "php"
        require(owner == os.environ["PROOF_OWNER"], "public admission owner")
        results.append(operation)
    require(len(set(results)) == 2, "one independent Operation per request")
    activities = [row[0] for row in db.execute(
        "select id from activity_log where id > ? and command='node:executor:proof' order by id", (start,)
    )]
    require(len(activities) == 2, "one Activity per public request")
    limit = time.monotonic() + 8
    while True:
        log = root / "reverb.jsonl"
        events = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
        relevant = [entry for entry in events if entry["type"].startswith("operation.") and entry["id"] in results]
        audits = [entry for entry in events if entry["type"].startswith("activity.") and entry["id"] in activities]
        if len(relevant) >= 6 and len(audits) >= 4:
            break
        require(time.monotonic() < limit, "paired Reverb subscriber timed out")
        time.sleep(0.1)
    envelopes = []
    for operation in results:
        frames = [entry for entry in relevant if entry["id"] == operation]
        expected = [("operation.created", 1, "queued"), ("operation.updated", 2, "running"),
                    ("operation.updated", 3, "succeeded")]
        require(len(frames) == len(expected), "one frame per committed Operation transition")
        for frame, (event, sequence, state) in zip(frames, expected, strict=True):
            require(set(frame) == {"type", "id", "at", "data"} and isinstance(frame["at"], str),
                    "PHP-compatible Reverb envelope")
            payload = {"id": operation, "kind": "executor.proof", "target_type": "node",
                       "target_id": target, "status": state, "sequence": sequence, "current_step": None}
            require(frame["type"] == event and frame["data"] == payload,
                    "PHP-compatible ordered Reverb payload")
            envelopes.append({key: value for key, value in frame.items() if key != "at"})
    audit_frames = []
    for index, activity in enumerate(activities):
        frames = [entry for entry in audits if entry["id"] == activity]
        require([entry["type"] for entry in frames] == ["activity.created", "activity.updated"],
                "one Activity create and completion frame per request")
        for frame, state in zip(frames, ("running", "succeeded"), strict=True):
            require(set(frame) == {"type", "id", "at", "data"}, "PHP-compatible Activity envelope")
            data = {key: value for key, value in frame["data"].items()
                    if key not in {"id", "occurred_at", "duration_ms", "request_id"}}
            require(data["command"] == "node:executor:proof" and data["status"] == state
                    and data["target_node_id"] == (target if state == "succeeded" else None),
                    "Activity payload identifies the proved request")
            audit_frames.append({"type": frame["type"], "request": index, "data": data})
    return {"effects_verified": True, "effects": [{
        "http": 200, "mcp": 200, "operations": len(results), "activities": len(activities),
        "signed_noop_receipts": len(results), "live_notices_verified": True,
        "operation_frames": envelopes, "activity_frames": audit_frames,
    }]}


if sys.argv[1] == "compare":
    php, rust = [json.loads(Path(path).read_text()) for path in sys.argv[2:]]
    require(php == rust, "public executor proof parity differed")
    result = {**rust, "parity": True}
else:
    result = run(Path(sys.argv[2]))
print(json.dumps(result, separators=(",", ":")))
