"""Capture held-session admission and compare the ordinary Gateway's Reverb frames."""
from collections import Counter
from http.client import HTTPConnection
import hashlib
import json
from pathlib import Path
import sqlite3
import sys
import uuid


mode, root_arg, host, owner = sys.argv[1:]
root = Path(root_arg)
fixture = json.loads((root / "held-fixture.json").read_text())
capture = root / owner
db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)


def call(selector, mcp=False, expected=202):
    client = HTTPConnection(host, 18080, timeout=5)
    request_id = str(uuid.uuid4())
    headers = {"Accept": "application/json", "X-Orbit-Request-Id": request_id}
    if mcp:
        client.request("POST", "/mcp", json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "conn-environment-session", "arguments": {"environment": selector}},
        }), {**headers, "Content-Type": "application/json"})
    else:
        client.request("GET", f"/api/v1/conn/environments/{selector}/session", headers=headers)
    response = client.getresponse()
    assert response.status == (200 if mcp else expected), (mode, selector, response.status)
    payload = json.load(response)
    if mcp:
        result = payload["result"]
        assert not result.get("isError"), (mode, selector)
        payload = json.loads(result["content"][0]["text"])
        client.close()
        return payload["operation"]["id"]
    cache_control = response.getheader("Cache-Control", "")
    client.close()
    if expected == 200:
        assert "no-store" in cache_control
        token = payload["data"]["access_token"]
        assert hashlib.sha256(token.encode()).hexdigest() == fixture["held_digest"]
        assert db.execute("select count(*) from activity_log where instr(properties, ?) > 0", (token,)).fetchone()[0] == 0
        return None
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        assert db.execute("select count(*) from activity_log where request_id = ? and error_code = ?",
                          (request_id, "conn.gateway_unavailable")).fetchone()[0] == 1
        return None
    return payload["data"]["id"], payload["meta"]["request_id"]



def cancel(leg, mcp=False, expected=200):
    operation = fixture["legs"][leg]["cancel_operation"]
    request_id = str(uuid.uuid4())
    client = HTTPConnection(host, 18080, timeout=5)
    headers = {"Accept": "application/json", "Content-Type": "application/json",
               "X-Orbit-Request-Id": request_id}
    if mcp:
        client.request("POST", "/mcp", json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "conn-operation-cancel", "arguments": {"operation": operation}},
        }), headers)
    else:
        client.request("POST", f"/api/v1/conn/operations/{operation}/cancel", "{}", headers)
    response = client.getresponse()
    assert response.status == expected, (mode, leg, response.status)
    payload = json.load(response)
    client.close()
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        assert db.execute("select count(*) from activity_log where request_id = ? and error_code = ?",
                          (request_id, "conn.gateway_unavailable")).fetchone()[0] == 1
        return None
    if mcp:
        result = payload["result"]
        assert not result.get("isError"), (mode, leg)
        payload = json.loads(result["content"][0]["text"])
    data = payload["data"]
    assert data["id"] == operation and data["status"] == "cancelled" and data["cancel_requested"]
    recovery = data["result"]["recovery"]
    assert recovery["state"] == "retained_for_retry"
    assert recovery["retry"]["command"] == "instance:create"
    assert recovery["destroy"]["instance_id"] == fixture["legs"][leg]["cancel_instance"]
    assert db.execute("select lock_key from operations where id = ?", (operation,)).fetchone() == (None,)
    assert db.execute("select status from instances where id = ?",
                      (fixture["legs"][leg]["cancel_instance"],)).fetchone() == ("reserved",)
    return data["sequence"], request_id


def launch(leg, case, expected=202):
    client = HTTPConnection(host, 18080, timeout=5)
    request_id = str(uuid.uuid4())
    client.request("POST", "/api/v1/conn/launches", json.dumps(case["body"]), {
        "Accept": "application/json", "Content-Type": "application/json",
        "Idempotency-Key": case["key"], "X-Orbit-Request-Id": request_id,
    })
    response = client.getresponse()
    assert response.status == expected, (mode, leg, case["body"]["target"]["kind"], response.status)
    payload = json.load(response)
    client.close()
    assert db.execute("select count(*) from activity_log where request_id = ?", (request_id,)).fetchone()[0] == 0
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        return None
    data = payload["data"]
    assert data["launch_id"] == case["key"] and data["profile_id"] == fixture["profile_id"]
    assert data["initiator_node_id"] == fixture["caller_id"]
    assert data["phase"] == ("cancelling" if mode == "switchback" else "preparing")
    target = case["body"]["target"]
    assert data["instance_id"] == target.get("instance_id")
    assert data["target_node_id"] == (fixture["default_node"] if target["kind"] == "new" else fixture["caller_id"])
    return data



def cancel_launch(case, expected=202):
    operation = case["result"]["id"]
    client = HTTPConnection(host, 18080, timeout=5)
    request_id = str(uuid.uuid4())
    client.request("POST", f"/api/v1/conn/launches/{operation}/cancel", "{}", {
        "Accept": "application/json", "Content-Type": "application/json",
        "X-Orbit-Request-Id": request_id,
    })
    response = client.getresponse()
    assert response.status == expected, (mode, case["body"]["target"]["kind"], response.status)
    payload = json.load(response)
    client.close()
    assert db.execute("select count(*) from activity_log where request_id = ?", (request_id,)).fetchone()[0] == 0
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        return None
    data = payload["data"]
    assert data["id"] == operation and data["status"] == "waiting" and data["phase"] == "cancelling"
    assert data["cancel_requested"] and data["stages"]["cleanup"]["status"] == "running"
    return data


def retry_launch(case, expected=202):
    operation = case["result"]["id"]
    client = HTTPConnection(host, 18080, timeout=5)
    request_id = str(uuid.uuid4())
    target = case.get("target", "launch")
    client.request("POST", f"/api/v1/conn/launches/{operation}/retry", json.dumps({"target": target}), {
        "Accept": "application/json", "Content-Type": "application/json",
        "X-Orbit-Request-Id": request_id,
    })
    response = client.getresponse()
    assert response.status == expected, (mode, operation, response.status)
    payload = json.load(response)
    client.close()
    assert db.execute("select count(*) from activity_log where request_id = ?", (request_id,)).fetchone()[0] == 0
    if expected == 503:
        assert payload["error"]["code"] == "conn.gateway_unavailable"
        return None
    if expected == 409:
        assert payload["error"]["code"] == "conn.launch_retry_unavailable"
        return None
    data = payload["data"]
    assert data["id"] == operation
    if target == "application":
        assert data["status"] == "succeeded" and data["phase"] == "ready" and data["poll_after_seconds"] == 2
        assert data["actions"]["retry_application"]["reason"] == "An application retry is already recorded."
    else:
        assert data["status"] == "waiting" and data["phase"] == "preparing"
        assert data["actions"]["retry_launch"]["reason"] == "A launch retry is already recorded."
    return data

def launch_cases(leg):
    targets = [{"kind": "existing", "instance_id": fixture["legs"][leg]["instance_id"]},
               {"kind": "new", "name": f"proof-{leg}-{uuid.uuid4().hex[:8]}"}]
    return [{"key": str(uuid.uuid4()), "body": {
        "expected_profile_id": fixture["profile_id"], "expected_node_id": fixture["caller_id"],
        "project_id": fixture["project_id"], "target": target, "prompt": "Launch parity fixture",
        "source": "mobile", "command_id": str(uuid.uuid4()), "thread_id": str(uuid.uuid4()),
        "message_id": str(uuid.uuid4()),
    }} for target in targets]

def frames(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines()]


if mode == "capture":
    operation, request_id = call(fixture["legs"][owner]["selector"])
    request_body, = db.execute(
        "select json_extract(input, '$.intent.request_body') from operations where id = ?",
        (operation,),
    ).fetchone()
    assert json.loads(request_body)["orbitHeld"] is True, (owner, "held-session provenance")
    assert call(fixture["legs"][owner]["selector"], mcp=True) == operation
    sequence, cancel_request = cancel(owner)
    assert cancel(owner, mcp=True)[0] == sequence
    capture.joinpath("cancel-case.json").write_text(json.dumps({"sequence": sequence, "request_id": cancel_request}))
    launches = launch_cases(owner)
    for case in launches:
        case["result"] = launch(owner, case)
        assert launch(owner, case) == case["result"]
        case["cancelled"] = cancel_launch(case)
        assert cancel_launch(case) == case["cancelled"]
    capture.joinpath("launch-cases.json").write_text(json.dumps(launches))
    retry_case = launch_cases(owner)[0]
    retry_case["result"] = launch(owner, retry_case)
    retry_launch(retry_case, expected=409)
    capture.joinpath("retry-case.json").write_text(json.dumps(retry_case))
    application = launch_cases(owner)[0]
    application["target"] = "application"
    application["result"] = launch(owner, application)
    capture.joinpath("application-retry-case.json").write_text(json.dumps(application))
    capture.joinpath("held-case.json").write_text(json.dumps({"operation": operation, "request_id": request_id}))
elif mode == "retry-capture":
    for filename in ("retry-case.json", "application-retry-case.json"):
        retry_case = json.loads((capture / filename).read_text())
        retry_case["retried"] = retry_launch(retry_case)
        assert retry_launch(retry_case) == retry_case["retried"]
        capture.joinpath(filename).write_text(json.dumps(retry_case))
elif mode == "switchback":
    for leg in ("php", "rust"):
        case = json.loads((root / leg / "held-case.json").read_text())
        assert call(fixture["legs"][leg]["selector"], mcp=True) == case["operation"]
        cancelled = json.loads((root / leg / "cancel-case.json").read_text())
        assert cancel(leg, mcp=True)[0] == cancelled["sequence"]
        launches = json.loads((root / leg / "launch-cases.json").read_text())
        for case in launches:
            assert launch(leg, case) == case["cancelled"]
            assert cancel_launch(case) == case["cancelled"]
        for filename in ("retry-case.json", "application-retry-case.json"):
            retry_case = json.loads((root / leg / filename).read_text())
            assert retry_launch(retry_case) == retry_case["retried"]
    print("conn-held-switchback=matched")
elif mode == "offline":
    call(fixture["legs"]["rust"]["selector"], expected=503)
    cancel("rust", expected=503)
    launch("rust", launch_cases("rust")[0], expected=503)
    cancelled = json.loads((root / "rust" / "launch-cases.json").read_text())
    cancel_launch(cancelled[0], expected=503)
    retry_case = json.loads((root / "rust" / "retry-case.json").read_text())
    retry_launch(retry_case, expected=503)
    print("conn-held-backend-outage=matched")
elif mode == "read-held":
    call(fixture["legs"]["rust"]["selector"], expected=200)
    print(f"conn-held-credential-read={owner}")
elif mode == "compare":
    notices = Counter()
    for line in (root / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        notices[runtime, *json.loads(notice)] += 1
    normalized = []
    cancellations = []
    launches = []
    cancelled_launches = []
    retries = []
    for leg in ("php", "rust"):
        path = root / leg
        case = json.loads((path / "held-case.json").read_text())
        batch = []
        cancellation = []
        cancelled = json.loads((path / "cancel-case.json").read_text())
        launch_batch = []
        cancelled_batch = []
        for launch_case in json.loads((path / "launch-cases.json").read_text()):
            data = launch_case["result"]
            assert not any(key[2].startswith("operation.") and key[3] == data["id"] for key in notices)
            for field in ("id", "launch_id", "target_node_id", "created_at"):
                data.pop(field)
            data["instance_id"] = "existing" if data["instance_id"] is not None else None
            launch_batch.append(data)
            control = launch_case["cancelled"]
            for field in ("id", "launch_id", "target_node_id", "created_at", "started_at"):
                control.pop(field)
            control["stages"]["cleanup"]["started_at"] = "timestamp"
            control["instance_id"] = "existing" if control["instance_id"] is not None else None
            cancelled_batch.append(control)

        launches.append(launch_batch)
        cancelled_launches.append(cancelled_batch)
        for filename in ("retry-case.json", "application-retry-case.json"):
            retry_case = json.loads((path / filename).read_text())
            retried = retry_case["retried"]
            assert not any(key[2].startswith("operation.") and key[3] == retried["id"] for key in notices)
            for field in ("id", "launch_id", "instance_id", "target_node_id", "created_at", "finished_at"):
                retried.pop(field)
            if retried["children"]["completion_operation_id"] is not None:
                retried["children"]["completion_operation_id"] = "completion"
                retried["stages"]["application_preview"]["finished_at"] = "timestamp"
            retries.append(retried)
        for frame in frames(path / "frames.jsonl"):
            event = frame["event"]
            payload = json.loads(frame["data"])
            data = payload["data"]
            identifier = payload["id"]
            if event == "operation.updated" and identifier == fixture["legs"][leg]["cancel_operation"]:
                assert notices[leg, "orbit", event, identifier, data["sequence"]] == 1
                assert data["sequence"] == cancelled["sequence"]
                data["id"] = payload["id"] = "cancelled-operation"
                data["target_id"] = "retained-instance"
                payload["at"] = "timestamp"
                cancellation.append(payload)
                continue
            if event == "activity.created" and data["request_id"] == cancelled["request_id"]:
                assert notices[leg, "orbit", event, identifier, None] == 1
                data["id"] = payload["id"] = "activity"
                data["request_id"] = "cancel-request"
                data["occurred_at"] = "timestamp"
                data["duration_ms"] = 0
                payload["at"] = "timestamp"
                cancellation.append(payload)
                continue
            if event == "operation.created" and identifier == case["operation"]:
                data["id"] = payload["id"] = "operation"
                data["target_id"] = "pairing"
            elif event == "activity.created" and data["request_id"] == case["request_id"]:
                data["id"] = payload["id"] = "activity"
                data["request_id"] = "request"
                data["occurred_at"] = "timestamp"
                data["duration_ms"] = 0
            else:
                continue
            assert frame["channel"] == "private-orbit"
            assert notices[leg, "orbit", event, identifier, data.get("sequence")] == 1
            payload["at"] = "timestamp"
            batch.append(payload)
        assert [row["type"] for row in batch] == ["operation.created", "activity.created"], (leg, batch)
        normalized.append(batch)
        assert sorted(row["type"] for row in cancellation) == ["activity.created", "operation.updated"]
        cancellations.append(sorted(cancellation, key=lambda row: row["type"]))
    assert normalized[0] == normalized[1], "held-session frames differ"
    print("conn-held-admission-reverb=matched")
    assert cancellations[0] == cancellations[1], "cancel record frames differ"
    print("conn-cancel-reverb-switchback=matched")
    assert launches[0] == launches[1], "launch admission snapshots differ"
    print("conn-launch-http-switchback-and-reverb-silence=matched")
    assert cancelled_launches[0] == cancelled_launches[1], "cancelled launch snapshots differ"
    print("conn-launch-cancel-http-switchback-and-reverb-silence=matched")
    assert retries[:2] == retries[2:], "launch retry snapshots differ"
    print("conn-launch-retry-http-switchback-and-reverb-silence=matched")
else:
    raise SystemExit("unknown proof step")
