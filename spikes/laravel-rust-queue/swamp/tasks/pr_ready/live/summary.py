"""Report only sanitized public results, request counts and run identifiers."""
from collections import Counter
import json
from pathlib import Path
import sys

base = Path(sys.argv[1])
run = json.loads((base / "run.json").read_text())
result = json.loads((base / "result.json").read_text())
events = Counter(json.loads(line)["event"] for line in (base / "forge.log").read_text().splitlines())
assert run["status"] == "succeeded"
for event in ["ready_grant", "ready_mutation", "ready_revoke", "merge_grant", "head_guarded_squash", "merge_revoke", "approval_read"]:
    assert events[event] == 1, (event, events)
assert events["write_pr_read"] == (3 if base.name == "rust" else 2), events
assert events["independent_read"] == 3, events
print(json.dumps({
    **result, "run_id": run["id"], "completed_at": run["completedAt"],
    "job": "pull-request", "assert_step": "forge-and-operation-results", "forge_calls": events,
}))
