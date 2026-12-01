"""Use the pinned Tool write planner and the literal APT branch of the pinned removal workflow."""
from pathlib import Path
import json
import re
import subprocess
import sys
import yaml

root = Path(__file__).resolve().parents[3]
plan = json.loads(subprocess.check_output(["deno", "run", "--no-config", str(root / "tools/proofs/package/reference.ts")]))
wf = yaml.safe_load((root / "swamp/workflows/workflow-operation-tool-remove-209.yaml").read_text())
expr = next(step for job in wf["jobs"] for step in job["steps"] if step["name"] == "Remove the package")["task"]["inputs"]["argv"]
branch = re.search(r'inputs.intent.manager == "apt" \? (\[.*?\]) :', expr)
plan["remove"] = json.loads(branch[1].replace("inputs.intent.package", '"proof-coordinate"'))
Path(sys.argv[1]).write_text(json.dumps(plan, indent=2) + "\n")
