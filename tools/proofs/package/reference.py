"""Execute the existing workflow's APT command arguments on the independent reference target."""
from pathlib import Path
import json
import subprocess
import sys

bundle = Path(__file__).resolve().parent
fixture, action = sys.argv[1:]
plan = json.loads((bundle / "reference.json").read_text())
argv = plan[action]
result = subprocess.run([bundle / "fx", fixture, "target", "ref", *argv], capture_output=True, text=True)
print(json.dumps({"argv": argv, "code": result.returncode, "stdout": result.stdout, "stderr": result.stderr}))
result.check_returncode()
