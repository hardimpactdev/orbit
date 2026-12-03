"""Run one arm of a nested public database proof using the existing fixture adapters."""

import json
import os
from pathlib import Path
import subprocess
import sys

case, arm, fixture, port, endpoint, phase = sys.argv[1:]
root = Path(__file__).resolve().parent
env = dict(os.environ, MDB_PUBLIC_PAIR="1", MDB_PUBLIC_PORT=port)
env.pop("MDB_PUBLIC_ENDPOINT", None)
if arm == "selected":
    env["MDB_PUBLIC_ENDPOINT"] = endpoint

if case in {"create", "import"}:
    command = [sys.executable, str(root / fixture / "create" / "stock.py"), case, fixture, port]
    phases = ("setup", "exercise") if phase == "exercise" else ("cleanup",)
else:
    command = [sys.executable, str(root / "fixture.py"), case, fixture]
    phases = (phase,)

for step in phases:
    subprocess.run([*command, step], env=env, check=True)

print(json.dumps({"arm": arm, "phase": phase, "verified": True}))
