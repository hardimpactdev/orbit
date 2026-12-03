"""Invoke the real Artisan command once, then observe the ordinary Operation endpoint."""
import json
import re
import subprocess
import sys
import time
from pathlib import Path

directory, gateway, owner = sys.argv[1:]
run = Path(directory)
evidence = run / "evidence"
deadline_ms, cadence_ms = 80_000, 100
start = time.monotonic_ns()
started = time.time_ns()
command = subprocess.run(
    [gateway, directory, "artisan", "orbit:caddy-build", "cc-target"],
    capture_output=True, text=True, timeout=30, check=False,
)
accepted = time.monotonic_ns()
stdout = command.stdout
operation = re.search(r"Caddy publication submitted for Node \[cc-target\]\. Operation \[(\d+)\]\.", stdout)
record = {
    "command": ["php", "artisan", "orbit:caddy-build", "cc-target"],
    "exit": command.returncode, "stdout": stdout, "stderr": command.stderr,
    "start_wall_ns": started, "start_ns": start, "acceptance_ns": accepted,
    "acceptance_boundary": "command return (buffered output)", "poll_interval_ms": cadence_ms,
}
(evidence / "submission.json").write_text(json.dumps(record) + "\n")
print(stdout.strip(), flush=True)
if command.returncode != 0 or operation is None:
    sys.exit(1)
operation_id = int(operation[1])
(evidence / "operation-id").write_text(f"{operation_id}\n")
observer = None
if owner == "php":
    with (evidence / "subscriber.log").open("w") as log:
        observer = subprocess.Popen(
            [gateway, directory, str(Path(gateway).parent / "observe.php"), str(operation_id)],
            stdout=log, stderr=subprocess.STDOUT,
        )
try:
    count = 0
    while True:
        target = accepted + count * cadence_ms * 1_000_000
        remaining = target - time.monotonic_ns()
        if remaining > 0:
            time.sleep(remaining / 1e9)
        began = time.monotonic_ns()
        if began > accepted + deadline_ms * 1_000_000:
            break
        response = subprocess.run([
            "curl", "--noproxy", "*", "--silent", "--show-error", "--max-time", "3",
            "--cacert", str(run / "front.pem"), "-w", "\n%{http_code}",
            f"https://10.233.0.1:18443/api/v1/operations/{operation_id}",
        ], capture_output=True, text=True, check=False)
        observed = time.monotonic_ns()
        body, _, code = response.stdout.rpartition("\n")
        try:
            document = json.loads(body)
        except ValueError:
            document = None
        details = {
            "request_ns": began, "observed_ns": observed, "http": code, "exit": response.returncode,
            "body": document if document is not None else body, "stderr": response.stderr,
        }
        with (evidence / "polls.jsonl").open("a") as log:
            log.write(json.dumps(details) + "\n")
        data = (document or {}).get("data", {})
        if code == "200" and data.get("status") in {"succeeded", "failed", "cancelled", "interrupted"}:
            expected = (evidence / "desired.sha256").read_text().strip()
            result = data.get("result") or {}
            elapsed_ms = (observed - accepted) / 1_000_000
            print(f"terminal={data['status']} ready={str(result.get('ready')).lower()} result={result.get('result')} version={result.get('version')} operation={operation_id} acceptance_to_terminal_ms={elapsed_ms:.3f}")
            if (data.get("id"), data.get("target_type"), data.get("target_id"), data.get("kind"), data.get("status")) != (operation_id, "node_route_projection", 2, "route.caddy_converge", "succeeded"):
                sys.exit(1)
            if result != {"ready": True, "result": "published", "version": expected[:32]}:
                sys.exit(1)
            break
        count = max(count + 1, (observed - accepted) // (cadence_ms * 1_000_000))
    if began > accepted + deadline_ms * 1_000_000:
        print("terminal=timeout", file=sys.stderr)
        sys.exit(1)
finally:
    if observer and observer.poll() is None:
        try:
            observer.wait(timeout=2)
        except subprocess.TimeoutExpired:
            observer.terminate()
            observer.wait(timeout=3)
