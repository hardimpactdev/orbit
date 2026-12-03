"""Extract only step statuses and recognized failure reasons from a private Swamp run."""
import json
import re
import sqlite3
import subprocess
import sys
import uuid
from pathlib import Path

base = Path(sys.argv[1])
case = (base / "case").read_text()
with sqlite3.connect(base / "gateway.sqlite") as db:
    row = db.execute("SELECT id, status, error_code, state FROM operations WHERE kind=?", (case,)).fetchone()
if row is None:
    print('{"admitted":false}')
    sys.exit(0)
identifier, status, error_code, state = row
state = json.loads(state)
verdict = {"admitted": True, "status": status, "error_code": error_code,
           "owner": state.get("engine", {}).get("owner")}
if verdict["owner"] == "rust":
    with sqlite3.connect(f"file:{base}/gateway.sqlite?mode=ro", uri=True) as db:
        steps = db.execute(
            "SELECT name, status, sends, error_code FROM operation_engine_steps "
            "WHERE operation_id=? ORDER BY id", (identifier,),
        ).fetchall()
    verdict["steps"] = [
        {"name": name, "status": status, "sends": sends, "error_code": code}
        for name, status, sends, code in steps
        if re.fullmatch(r"[a-z0-9-]+", name)
        and status in ("pending", "sent", "done", "failed")
        and (code is None or re.fullmatch(r"[a-z0-9_.-]+", code))
    ]
run = state.get("swamp_run_id")
if run and not run.startswith("engine-"):
    verdict["product_run_id"] = str(uuid.UUID(run))
    result = subprocess.run(
        ["swamp", "workflow", "history", "get", run, "--server", "ws://127.0.0.1:9418",
         "--token-file", str(base / "user-read.token"), "--repo-dir", str(base / "repo"), "--json"],
        capture_output=True, timeout=30, check=False,
    )
    if result.returncode == 0:
        history = json.loads(result.stdout)
        verdict["history"] = []

        def collect(value):
            if isinstance(value, dict):
                name, status = value.get("name"), value.get("status")
                if isinstance(name, str) and re.fullmatch(r"[a-zA-Z0-9 _-]{1,65}", name) \
                        and status in ("succeeded", "failed", "skipped", "completed", "cancelled"):
                    verdict["history"].append({"name": name, "status": status})
                for child in value.values():
                    collect(child)
            elif isinstance(value, list):
                for child in value:
                    collect(child)

        collect(history)
        verdict["indicators"] = sorted(set(re.findall(
            r"Unknown behavior type|not registered|Permission denied|Host key verification failed|"
            r"Connection refused|certificate verify failed|No such file or directory|"
            r"Could not find or access|no matching host key|not permitted|"
            r"MODULE FAILURE|Failed to import|required property|SSH connection failed|"
            r"deno bundle failed|not installed", result.stdout.decode(errors="replace"), re.I,
        )))
print(json.dumps(verdict))
