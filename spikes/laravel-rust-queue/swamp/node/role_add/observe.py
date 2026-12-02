import json
import os
import re
import subprocess
import sys
import time
from http.client import HTTPConnection
from pathlib import Path


def require(condition, label):
    if not condition:
        raise RuntimeError(label)


def observe(expected_events=None):
    raw = subprocess.check_output(["php", str(bundle / "fixture.php"), "observe", case])
    state = json.loads(raw)
    if case != "role_converge":
        node_id = state["target"]["id"]
        if "jetstream_events" in state:
            stream = [event for event in state.pop("jetstream_events") if event["id"] == node_id]
            wire = Path.home() / "reverb.jsonl"
            limit = time.monotonic() + 5
            while True:
                events = [] if not wire.exists() else [
                    event for line in wire.read_text().splitlines()
                    if (event := json.loads(line))["id"] == node_id
                ]
                if stream == events and (expected_events is None or len(events) == expected_events):
                    break
                require(time.monotonic() < limit, "JetStream and Reverb notice envelopes or counts differ")
                time.sleep(0.05)
                refreshed = subprocess.check_output(["php", str(bundle / "fixture.php"), "observe", case])
                stream = [event for event in json.loads(refreshed)["jetstream_events"] if event["id"] == node_id]
            state["live_notices_verified"] = True
        else:
            log = Path("storage/logs/laravel.log")
            entries = [] if not log.exists() else re.findall(
                r"Broadcasting \[node.updated\] on channels \[private-orbit\] with payload:\s*(\{.*?\n\})",
                log.read_text(), re.DOTALL,
            )
            events = [event for entry in entries if (event := json.loads(entry))["id"] == node_id]
        state["node_events"] = [event["data"] for event in events]
    return state


def request(method, path, body=None, key=None, source="127.0.0.1", *, mcp=False):
    headers = {"Accept": "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    if key is not None:
        headers["Idempotency-Key"] = key
    if mcp:
        headers["Accept"] = "application/json, text/event-stream"
    connection = HTTPConnection("127.0.0.1", 18431, timeout=5, source_address=(source, 0))
    try:
        connection.request(method, "/mcp" if mcp else "/api/v1/" + path,
                           body=None if body is None else json.dumps(body).encode(), headers=headers)
        response = connection.getresponse()
        try:
            return response.status, json.load(response)
        except (UnicodeDecodeError, json.JSONDecodeError):
            raise RuntimeError(f"HTTP {response.status} returned a non-JSON response") from None
    finally:
        connection.close()


def role_tool(method, target, body, key, source="127.0.0.1"):
    removing = method == "DELETE"
    arguments = {"node": target, "Idempotency-Key": key, **body}
    if removing:
        arguments["role"] = "agent"
    status, payload = request("POST", "", {
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "node-role-remove" if removing else "node-role-add", "arguments": arguments},
    }, source=source, mcp=True)
    require(status == 200 and "result" in payload, f"MCP tool call returned HTTP {status}")
    tool = payload["result"]
    try:
        return tool.get("isError", False), json.loads(tool["content"][0]["text"])
    except (KeyError, IndexError, TypeError, json.JSONDecodeError):
        raise RuntimeError("MCP role tool returned an unexpected response") from None


def refusal(method, path, body, status, code, key=None):
    before = observe()
    observed_status, response = request(method, path, body, key)
    require((observed_status, response.get("error", {}).get("code")) == (status, code),
            f"expected {status} {code}, received {observed_status} {response.get('error', {}).get('code')}")
    require(observe() == before, "refusal preserved persisted state")


def exercise(method, path, body, expected_target, expected_result):
    before = observe()
    key = f"php-baseline-{len(before['operations'])}"
    denied_status, denied = request(method, path, body, key, source="127.0.0.3")
    require((denied_status, denied.get("error", {}).get("code")) == (403, "node_access.required"),
            "ordinary PHP rejected caller without a directed grant")
    require(observe() == before, "denied caller preserved persisted state")
    fixture = ["php", str(bundle / "fixture.php")]
    subprocess.check_call([*fixture, "hold", case])
    try:
        refusal(method, path, body, 409, "operation.target_busy", key)
        if before.get("live_notices_verified"):
            failed, held = role_tool(method, before["target"]["id"], body, key)
            require(failed and (held.get("status"), held.get("error", {}).get("code")) == (409, "operation.target_busy"),
                    "MCP used the shared Node writer hold")
    finally:
        subprocess.check_call([*fixture, "release", case])
    require(observe() == before, "shared Node writer hold released after refusal")
    started = time.monotonic_ns()
    status, payload = request(method, path, body, key)
    elapsed_ms = (time.monotonic_ns() - started) // 1_000_000
    require(status == 202, f"admission HTTP {status}, error {payload.get('error', {}).get('code')}")
    receipt = payload["data"]
    expected_events = len(before.get("node_events", [])) + 1
    after = observe(expected_events)
    operation = after["operations"][-1]
    require(len(after["operations"]) == len(before["operations"]) + 1, "one new Operation")
    require(operation["owner"] == os.environ["PROOF_OWNER"], "stored admission owner")
    require(operation["kind"] == receipt["kind"] == "node." + case, "Operation kind")
    require(operation["status"] == receipt["status"] == "succeeded", "immediate terminal success")
    require(operation["id"] == receipt["id"], "stored receipt ID")
    require(operation["result"] == receipt["result"], "stored receipt result")
    require(operation["lock_key"] is None and operation["operation_version"] == 1, "released hold and pinned version")
    require(receipt["sequence"] == 2, "record-only sequence")
    require(after["neighbor"] == before["neighbor"], "unrelated assignment and setting")
    require(not operation["native_run"], "no product Swamp run")
    require(after["jobs"] == after["engine_steps"] == 0, "no queued or engine work")

    expected = expected_target(after["target"])
    require(after["target"] == expected, "persisted target effects")
    result = expected_result(after["target"])
    require(receipt["result"] == result, "receipt projection")

    event_payload = None
    if case != "role_converge":
        require(len(after["node_events"]) == len(before["node_events"]) + 1, "one NodeUpdated notice")
        event_payload = after["node_events"][-1]
        require(event_payload["primary_agent"] == expected["primary_agent"], "notice primary agent")
        require(event_payload["roles"] == (["agent"] if expected["assignment"] else []), "notice roles")

    replay_status, replay = request(method, path, body, key)
    require(replay_status == 202 and replay["data"] == receipt, "keyed replay")
    if after.get("live_notices_verified"):
        failed, tool = role_tool(method, before["target"]["id"], body, key)
        require(not failed and tool.get("operation") == receipt, "MCP replay returned the HTTP receipt")
        time.sleep(0.3)
    require(observe(expected_events) == after, "replay preserved persisted state")
    changed = ({**body, "purge_data": True} if method == "DELETE"
               else {**body, "clients": ["grok"]})
    refusal(method, path, changed, 409, "operation.idempotency_conflict", key)
    return {
        "http": status, "terminal": operation["status"], "operation_id": operation["id"],
        "elapsed_ms": elapsed_ms, "owner_verified": True, "directed_grant_verified": True, "shared_hold_verified": True, "fingerprint": operation["fingerprint"], "key_conflict": True,
        "receipt": {key: value for key, value in receipt.items() if key not in {"created_at", "started_at", "finished_at"}}, "replay": True, "before": before["target"],
        "expected": expected, "observed": after["target"], "result": result,
        "neighbor_unchanged": True, "product_swamp_run": False,
        "queued_jobs": after["jobs"],
        "engine_steps": after["engine_steps"],
        **({"live_notices_verified": True, "mcp_parity_verified": True} if after.get("live_notices_verified") else {}),
        **({"node_updated": event_payload} if event_payload is not None else {}),
    }



case = sys.argv[1]
bundle = Path(sys.argv[2])
initial = observe()["target"]
node_id = initial["id"]
path = f"nodes/{node_id}/roles"
result = {"node_id": node_id, "role": "agent"}
require(initial["assignment"] is None if case == "role_add" else
        initial["assignment"]["status"] == "active", "initial assignment")

if case == "role_add":
    effects = [exercise(
        "POST", path, {"role": "agent", "clients": ["codex"]},
        lambda actual: {**initial, "assignment": {"id": actual["assignment"]["id"], "status": "active"},
                        "clients": ["codex"]},
        lambda actual: {**result, "role_added": True, "assignment_id": actual["assignment"]["id"]},
    )]
elif case == "role_converge":
    refusal("POST", path, {"role": "agent", "converge_existing": True}, 422, "validation.failed")
    effects = [exercise(
        "POST", path, {"role": "agent", "converge_existing": True, "clients": clients},
        lambda actual: {**initial, "clients": clients or None},
        lambda actual: {**result, "clients": clients},
    ) for clients in (["codex"], [])]
elif case == "role_remove":
    refusal("DELETE", path + "/agent", {"force": False}, 422, "validation.failed")
    require(initial["primary_agent"] and initial["clients"] == ["claude"], "removal fixture")
    effects = [exercise(
        "DELETE", path + "/agent", {"force": True, "offline": False},
        lambda actual: {**initial, "assignment": None, "clients": None, "primary_agent": False},
        lambda actual: {**result, "assignment_id": initial["assignment"]["id"],
                        "role_removed": True, "offline": False},
    )]
else:
    raise RuntimeError("Unknown role case")

print(json.dumps({"effects_verified": True, "effects": effects}, separators=(",", ":")))
