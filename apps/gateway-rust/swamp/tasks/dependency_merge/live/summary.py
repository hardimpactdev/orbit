from collections import Counter
import json
from pathlib import Path
import sys

base = Path(sys.argv[1])
run = json.loads((base / "run.json").read_text())
result = json.loads((base / "result.json").read_text())
events = [json.loads(line)["event"] for line in (base / "forge.log").read_text().splitlines()]
counts = Counter(events)
assert run["status"] == "succeeded"
for event in ["policy_read_grant", "policy_read_revoke"]:
    assert counts[event] == 1, (event, counts)
assert counts["independent_read"] == 2, counts
already = result["already_merged"]
if already:
    assert counts["head_guarded_squash"] == 0
    assert counts["squash_write_grant"] == (0 if base.name == "rust" else 1)
    assert counts["squash_write_revoke"] == counts["squash_write_grant"]
    assert counts["write_pr_read"] == counts["registry_read"] == 0
else:
    for event in ["squash_write_grant", "repository_read", "files_read", "workflow_definitions_read",
                  "exact_head_runs_read", "exact_head_checks_read", "registry_read", "head_guarded_squash",
                  "squash_write_revoke"]:
        assert counts[event] == 1, (event, counts)
    assert counts["exact_contents_read"] == 3, counts
    if base.name == "rust":
        assert events.index("policy_read_revoke") < events.index("squash_write_grant")
        assert counts["write_pr_read"] == 2, counts
print(json.dumps({
    **result, "run_id": run["id"], "completed_at": run["completedAt"],
    "job": "pull-request", "assert_step": "forge-and-operation-results", "forge_calls": counts,
    "read_retired_before_write_grant": not already and events.index("policy_read_revoke") < events.index("squash_write_grant"),
}))
