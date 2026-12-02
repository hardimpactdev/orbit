"""Require the independent Swamp assertions and compare the retained public and host facts."""
import json
import re
import sys
from hashlib import sha256
from pathlib import Path

native_path, evidence = Path(sys.argv[1]), Path(sys.argv[2])
native = json.loads(native_path.read_text())
assert native["workflowName"] == "route-target-set-r2"
inputs = native["inputs"]
assert inputs["fixture"] == evidence.name


def require(job_name, step_name):
    [job] = [job for job in native["jobs"] if job["name"] == job_name]
    [step] = [step for step in job["steps"] if step["name"] == step_name]
    assert step["status"] == "succeeded", (job_name, step_name, step["status"])
    return {
        "job": job_name,
        "step": step_name,
        "status": step["status"],
        "started_at": step.get("startedAt"),
        "completed_at": step.get("completedAt"),
    }


assertions = [require("retarget", step) for step in ("a", "accepted", "ready", "b")]
assertions.append(require("cleanup", "cleaned"))
assert native["status"] == "succeeded"
assert (evidence / "accepted.code").read_text().strip() == "202"
accepted = json.loads((evidence / "accepted.json").read_text())
terminal = json.loads((evidence / "terminal.json").read_text())
operation = accepted["data"]["id"]
assert accepted["data"]["kind"] == terminal["data"]["kind"] == "route.target_set"
assert operation == terminal["data"]["id"] and terminal["data"]["status"] == "succeeded"
assert terminal["data"]["result"] == {"ready": True, "route_id": 1}
request_id = accepted["meta"]["request_id"]
assert isinstance(request_id, str) and request_id

digests = []
for instance, marker in ((1, "a"), (2, "b")):
    row = json.loads((evidence / f"route-{instance}.json").read_text())["data"]
    assert row["id"] == 1 and row["domain"] == "checkout.target-r2.test"
    assert row["status"] == "failed" and row["publication"] == "private" and row["web_root"] == "public"
    [target] = row["targets"]
    assert (target["instance_id"], target["position"]) == (instance, 0)
    assert row["target"] == target
    assert (evidence / f"https-{marker}.facts").read_text().strip() == "200 10.231.0.2 0 0"
    observed = (evidence / f"observed-{marker}.bin").read_bytes()
    assert observed == (evidence / f"expected-{marker}.bin").read_bytes()
    digests.append(sha256(observed).hexdigest())
assert digests[0] != digests[1]

[stored] = json.loads((evidence / "operation.json").read_text())
assert stored["id"] == operation and stored["target_id"] == 1
state = json.loads(stored["state"])
run = state["swamp_run_id"]
owner = inputs["owner"]
if owner == "rust":
    assert run == f"engine-{operation}" and state["engine"]["owner"] == "rust"
else:
    assert owner == "php" and re.fullmatch(r"[a-f\d]{8}(?:-[a-f\d]{4}){3}-[a-f\d]{12}", run)
    assert state.get("engine", {}).get("owner") != "rust"

request, response, finished, served = [
    int((evidence / f"{name}.ms").read_text())
    for name in ("request", "accepted", "terminal", "served")
]
assert request <= response <= finished <= served
print(json.dumps({
    "native_run": native["id"], "status": native["status"], "assertions": assertions,
    "owner": owner, "execution_run": run, "request_id": request_id,
    "operation_id": operation, "route_id": 1,
    "address": "10.231.0.2", "hostname": "checkout.target-r2.test",
    "marker_sha256": dict(zip(("A", "B"), digests)),
    "request_to_202_ms": response - request, "202_to_terminal_ms": finished - response,
    "terminal_to_B_ms": served - finished,
}, indent=2))
