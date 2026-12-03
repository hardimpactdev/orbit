"""Allowlist diagnostics from a failed private fixture."""
import json
import re
import sys
from pathlib import Path

fixture = Path(sys.argv[1])
pattern = re.compile(
    r"(?:runtime|launch) error at line \d+|Operation reached [a-z]+: [a-z_.]+|"
    r"Gateway HTTP status \d+|Fixture command [a-z]+ exited with status \d+|"
    r"Unexpected [A-Za-z ]+|Fixture qualification failed|Publication gate was not reached|"
    r"Release did not hold the manager during publication|Expected an unsettled Rust publication order|"
    r"Fixture did not stop on the requested side of publication|Interrupted release lost the failed install intent|"
    r"Terminal interruption left a hold or unowned release files|Interruption retired or retained the wrong version tree|"
    r"Retained release link or binary did not match the admitted pin|"
    r"Connection refused|Permission denied|No such file or directory|Could not resolve host|SSL certificate problem|deno bundle failed|failed to lookup address|"
    r"not a mount point|invalid argument|private-serve-exited|no-engine-capability-report"
    r"Document cleanup state is unavailable|RuntimeException|TypeError|LogicException|ArgumentCountError|BadMethodCallException|Undefined array key [A-Za-z0-9_]+|Call to undefined method [A-Za-z0-9_\\:]+|This behavior has no co-located extension files|"
    r"SQLSTATE\[[A-Z0-9]+\]|AssertionError|timed out|cURL error [0-9]+|engine[.][a-z_]+|"
    r"HTTP/[0-9.]+ [45][0-9]{2}|The requested URL returned error: [45][0-9]{2}"
)
diagnostics = {}
for path in sorted([*fixture.glob("*.log"), *fixture.glob("source/apps/gateway/storage/logs/*.log")]):
    try:
        log = path.read_text(errors="replace")
    except PermissionError:
        continue
    indicators = sorted(set(pattern.findall(log)))
    if path.name == "executor.log":
        indicators += sorted(set(re.findall(
            r"the archive and the destination (?:overlap|cannot be proved disjoint)|host[.]input_invalid|"
            r"unknown field `[a-z_]+`|missing field `[a-z_]+`|"
            r"archive[.]unpack [0-9]+:unpack failed", log
        )))
    if path.name == "worker.log":
        indicators += sorted(set(re.findall(
            r"(?:cluster-router-prepare|node-artifact-fetch|node-caddy-package) › [A-Za-z _-]+|"
            r"Command exited with code [0-9]+|exec failed on [0-9/]+ host", log
        )))
    if path.name == "apt-setup.log":
        indicators += sorted(set(re.findall(
            r"Could not open lock file|Could not create temporary file|Network is unreachable|"
            r"Unable to read|Failed to fetch|Certificate verification failed|"
            r"not signed|NO_PUBKEY|Conflicting values set|Could not execute|"
            r"unprivileged user|Missing Signed-By|Syntax error|"
            r"/etc/apt/[a-zA-Z/_.-]+|/var/lib/apt/[a-zA-Z/_.-]+", log
        )))
    if path.name == "laravel.log":
        indicators += sorted(set(re.findall(
            r"/(app/[A-Za-z0-9_/]+[.]php):([0-9]+)", log
        )))[-12:]
    if indicators:
        diagnostics[path.name] = indicators
if (fixture / "wire-counts.json").is_file():
    diagnostics["wire"] = json.loads((fixture / "wire-counts.json").read_text())
if (fixture / "history.json").is_file():
    try:
        diagnostics["operation"] = json.loads((fixture / "history.json").read_text())
    except ValueError:
        pass
print(json.dumps(diagnostics))
