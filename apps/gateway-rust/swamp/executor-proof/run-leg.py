#!/usr/bin/env python3
"""Use the managed Swamp identity and fixed requests from the private runner repository."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys

HERE = Path(__file__).resolve().parent
MANAGED = ["incus", "exec", "nested-gateway", "--force-noninteractive", "--", "runuser", "-u", "orbit", "--"]
ENV = ["env", "HOME=/home/orbit", "SWAMP_API_KEY_FILE=/home/orbit/.config/swamp/api-key", "SWAMP_NO_TELEMETRY=1", "SWAMP_NO_UPDATE_CHECK=1"]
WORKFLOW = "fixture-noop-one-round-trip"


def managed(command, *, timeout=25, input=None, check=True):
    return subprocess.run([*MANAGED, *command], input=input, capture_output=True, timeout=timeout, check=check)


def record(state, name, output):
    (state / name).write_bytes(output)


def native(remote, *arguments):
    return [*MANAGED, *ENV, "sh", "-ec", 'cd "$1/repo"; shift; exec swamp "$@"', "_", remote, *arguments]


def stage(remote, state, ready):
    managed(["bash", "-ec", 'umask 077; mkdir -m700 "$1"; mkfifo -m600 "$1/request" "$1/result"', "_", remote])
    try:
        initialized = managed([*ENV, "sh", "-ec", 'cd "$1"; exec swamp repo init repo --tool none --no-vault --json', "_", remote],
                              check=False)
        record(state, "swamp-init.json", initialized.stdout)
        record(state, "swamp-init.stderr", initialized.stderr)
        initialized.check_returncode()
        for name, body in (
            ("runner-step", (HERE / "runner-step").read_bytes()),
            ("repo/workflows/workflow-executor-proof.yaml", (HERE / "workflow-executor-proof.yaml").read_bytes()),
            ("ready.json", ready),
        ):
            managed(["sh", "-ec", 'umask 077; cat >"$1"', "_", f"{remote}/{name}"], input=body)
        validation = subprocess.run(native(remote, "workflow", "validate", WORKFLOW, "--json"),
                                    capture_output=True, timeout=30, check=False)
        record(state, "native-validation.json", validation.stdout)
        record(state, "native-validation.stderr", validation.stderr)
        validation.check_returncode()
    except BaseException:
        remove(remote)
        raise


def remove(remote):
    managed(["rm", "-rf", "--one-file-system", "--", remote])
    managed(["test", "!", "-e", remote])


def fixture(job, leg, action):
    return subprocess.run([sys.executable, "-B", str(job / "harness" / "fixture.py"), str(job), leg, action],
                          capture_output=True, timeout=45, check=False)


def exchange(remote, job, leg, mode):
    state = job / leg
    if mode == "handshake":
        name = "handshake"
        command = [*MANAGED, "bash", f"{remote}/runner-step", leg, "exchange"]
    else:
        name = "native-run"
        command = native(remote, "workflow", "run", WORKFLOW, "--input", f"leg={leg}", "--json")
    with (state / f"{name}.json").open("xb") as stdout, (state / f"{name}.stderr").open("xb") as stderr:
        with subprocess.Popen(command, stdout=stdout, stderr=stderr) as runner:
            try:
                marker = managed(["timeout", "45", "head", "-c", "16", f"{remote}/request"], timeout=48)
                if marker.stdout != (leg + "\n").encode():
                    raise RuntimeError("The fixed fixture leg marker did not match.")
                if mode == "handshake":
                    observation, status = {"handshake": leg}, 0
                else:
                    executed = fixture(job, leg, "act")
                    record(state, "round-trip.json", executed.stdout)
                    record(state, "round-trip.stderr", executed.stderr)
                    retired = fixture(job, leg, "cleanup")
                    record(state, "cleanup.json", retired.stdout)
                    record(state, "cleanup.stderr", retired.stderr)
                    status = int(executed.returncode != 0 or retired.returncode != 0)
                    observation = {"round_trip_failed": status != 0}
                    for result in (executed, retired):
                        if result.returncode == 0:
                            observation.update(json.loads(result.stdout))
                packet = f"{status}\n{json.dumps(observation, separators=(',', ':'))}\n".encode()
                if len(packet) > 16_384:
                    raise RuntimeError("The redacted observation exceeded the result bound.")
                managed(["timeout", "20", "tee", f"{remote}/result"], input=packet)
                return runner.wait(timeout=45)
            finally:
                if runner.poll() is None:
                    runner.terminate()


def main():
    os.umask(0o077)
    if len(sys.argv) != 4:
        raise SystemExit("Expected the private job, fixture leg and handshake or run.")
    job = Path(sys.argv[1]).resolve(strict=True)
    leg, mode = sys.argv[2:]
    if leg not in ("php", "rust") or mode not in ("handshake", "run") or not re.fullmatch(
        r"/srv/inner-pool/orbit-4225-complete-build\.[a-zA-Z0-9]+/executor-proof-10ca914a\.[a-zA-Z0-9]+", str(job)
    ):
        raise SystemExit("Unexpected proof job, leg or mode.")
    state = job / leg
    remote = f"/home/orbit/executor-proof-4225-10ca914a-{leg}"
    if mode == "handshake":
        ready = b'{"ready":false}\n'
    else:
        qualified = fixture(job, leg, "qualify")
        record(state, "qualification.json", qualified.stdout)
        record(state, "qualification.stderr", qualified.stderr)
        qualified.check_returncode()
        ready = qualified.stdout
    try:
        stage(remote, state, ready)
        try:
            return exchange(remote, job, leg, mode)
        finally:
            remove(remote)
            (state / f"{mode}-runner-cleanup").write_text("absent\n")
    finally:
        if mode == "run":
            cleanup = fixture(job, leg, "cleanup")
            record(state, "launcher-cleanup.json", cleanup.stdout)
            record(state, "launcher-cleanup.stderr", cleanup.stderr)
            cleanup.check_returncode()


if __name__ == "__main__":
    sys.exit(main())
