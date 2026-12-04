"""Project private Swamp history onto the fixture's public observations."""

import json
import sys
import uuid
from pathlib import Path


def step(job_name, step_name):
    job = next(item for item in run["jobs"] if item["name"] == job_name)
    item = next(item for item in job["steps"] if item["name"] == step_name)
    if job["status"] != "succeeded" or item["status"] != "succeeded":
        stderr = item.get("outputs", {}).get("stderr", "")
        for leg in ("php", "rust", "compare"):
            log = Path(f"{leg}.err")
            if log.is_file():
                stderr += "\n" + log.read_text(errors="replace")
        for line in stderr.splitlines():
            label = line.split(":", 1)[0]
            if label in ("RuntimeError", "AssertionError"):
                print(line, file=sys.stderr)
            elif line.lstrip().startswith("File ") and "/public-probe.py" in line:
                print(line.strip(), file=sys.stderr)
            elif label.endswith(("Error", "Exception")) and label.replace(".", "").isidentifier():
                print(label, file=sys.stderr)
        raise RuntimeError(f"Swamp {job_name}/{step_name}: {item['status']}")
    return item


case, source, instance, live, *candidate = sys.argv[1:]
run = json.loads(Path("run.json").read_text())
if not run["jobs"]:
    raise RuntimeError(f"Swamp returned zero jobs ({run.get('status')})")
retire = step("cleanup", "retire")
cleanup_assertion = step("cleanup", "retired")
exercise = step("baseline", "exercise")
effects_assertion = step("baseline", "effects")
effects = json.loads(exercise["outputs"]["stdout"])
cleanup = json.loads(retire["outputs"]["stdout"])
if run["status"] != "succeeded" or effects["effects_verified"] is not True or cleanup != {"leftovers": 0}:
    raise RuntimeError("Swamp verdict or fixture observations failed")

if candidate and effects.get("parity") is not True:
    raise RuntimeError("Swamp did not record PHP/Rust parity")

if live == "true" and not all(entry.get("live_notices_verified") is True for entry in effects["effects"]):
    raise RuntimeError("Swamp did not verify both live notice transports")

print(json.dumps({
    "case_id": f"node-{case.replace('_', '-')}-" + ("pair-live-notices" if live == "true" else "pair" if candidate else "stock-php"),
    "operation": f"node.{case}",
    "source_commit": source,
    "php_owner": "stock",
    **({"rust_source_commit": candidate[0], "rust_sha256": candidate[1],
        "php_vs_rust_parity": True} if candidate else {}),
    "instance": instance,
    "runner": "nested-gateway",
    "workflow_id": str(uuid.UUID(run["workflowId"])),
    "run_id": str(uuid.UUID(run["id"])),
    "started_at": run["startedAt"],
    "completed_at": run["completedAt"],
    "duration_ms": run["duration"],
    "status": run["status"],
    "baseline": {"job": "baseline", "assert_step": effects_assertion["name"], "status": effects_assertion["status"]},
    "cleanup": {"job": "cleanup", "assert_step": cleanup_assertion["name"], "status": cleanup_assertion["status"], **cleanup},
    "effects": [{key: value for key, value in entry.items() if key != "fingerprint"}
                for entry in effects["effects"]],
}, indent=2, sort_keys=True))
