"""Independently verify the real Node command and journal after retirement."""
import json
from pathlib import Path
import subprocess
import sys

base, name, owner = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
run = base / "runs" / name
verdict = json.loads((run / "scenario.json").read_text())

def target(*args):
    return subprocess.check_output([base / "fixture/fx", "target", name, "--", *args], text=True)

marker = "/home/orbit/.native-schedule-proof"
assert target("cat", marker).splitlines() == ["private-native-fixture-sentinel"] * 2
assert target("stat", "-c", "%U", marker).strip() == "orbit"
identifier = f"SYSLOG_IDENTIFIER=orbit-schedule-{verdict['enabled']}"
journal = target("journalctl", "--quiet", "--output=cat", "--no-pager", identifier)
assert journal.splitlines().count("native-schedule-journal") == 2
for key in ("disabled", "enabled"):
    del verdict[key]
verdict["parity"].update(account_verified=True, journal_markers=2)
(base / f"{owner}.json").write_text(json.dumps(verdict))
