"""Emit only sanitized observations from the Swamp and Forge fixtures."""
import json
from pathlib import Path
import sys

base = Path(sys.argv[1])
run = json.loads((base / "run.json").read_text())
result = json.loads((base / "result.json").read_text())
events = [json.loads(line)["event"] for line in (base / "forge.log").read_text().splitlines()]
assert events.count("read_issue") == 1, events
assert events.count("git_refs") == 2, events
assert events.count("git_upload_pack") == 3, events
assert events.count("git_pack_fetch") == 1, events
assert run["status"] == "succeeded", run["status"]
print(json.dumps({
    **result, "run_id": run["id"], "job": "sync", "assert_step": "public-result-and-signed-effects",
    "forge_requests": events, "completed_at": run["completedAt"],
}))
