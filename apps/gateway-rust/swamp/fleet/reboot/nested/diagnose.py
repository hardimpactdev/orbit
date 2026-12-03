import json, re, sys
from pathlib import Path
base=Path(sys.argv[1])
for capture in sorted(base.glob("ansible-drain-*.json")):
    try:
        payload=json.loads(capture.read_text())
        for play in payload.get("plays", []):
            for task in play.get("tasks", []):
                for outcome in task.get("hosts", {}).values():
                    if outcome.get("failed") or outcome.get("unreachable"):
                        print(json.dumps({"ansible_task":task.get("task", {}).get("name"), "indicators":sorted(set(re.findall(
                            r"No last item[^,;]*|No such file or directory|Permission denied|Could not resolve|Invalid user|sudo: [a-z]+|interpreter[^,:]+|failed to connect|open file|undefined",
                            str(outcome.get("msg","")), re.I
                        ))) }))
    except (OSError, ValueError):
        pass
p=base / "proof.json"
if p.is_file() and p.stat().st_size:
    data=json.loads(p.read_text())
    def summary(value):
        if isinstance(value, dict):
            return {k:summary(v) for k,v in value.items() if k in {"runId","id","status","name","jobs","steps"}}
        if isinstance(value, list):
            return [summary(v) for v in value]
        return value
    print(json.dumps({"proof":summary(data), "indicators":sorted(set(re.findall(
        r"Permission denied(?: \(publickey\))?|Connection refused|Host key verification failed|AssertionError|No such file or directory|exit code [0-9]+|sudo: [a-z]+|timed out",
        p.read_text(),
    ))) }))
