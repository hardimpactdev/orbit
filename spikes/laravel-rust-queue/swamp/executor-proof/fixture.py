#!/usr/bin/env python3
"""Enter the already enrolled disposable Incus fixture and print redacted observations."""

import base64
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys


NAMESPACE = "executor-proof-4225-10ca914a"
STOCK = "0517c52bf0120bfbaa7bc8259ae76aa00abf86a4"
DELIVERY = {
    "orbit-agent": ("observer_sha256", "/usr/local/bin/orbit-agent",
                    "de04dee08a8243ddb9bddef596d7d7fb168effd24820a88a6715f4df7f2f2274"),
    "orbit-executor": ("executor_sha256", "/usr/local/libexec/orbit-executor",
                       "8bdf19e0a891298c4e025fab1c143e3079cfc3afa1b1029f6496111f6c67d6dd"),
}
HOST_STATE = """
systemctl show orbit-agent.service orbit-executor.service -p ActiveState -p InvocationID
ip -br address show
ip -j route show table all
nft --stateless list ruleset
stat -c '%a %u %g %s %Y' /etc/orbit/executor/{node,enabled,gateway.pub}
"""


def run(args, label):
    completed = subprocess.run(args, capture_output=True, timeout=30, check=False)
    if completed.returncode:
        raise RuntimeError(f"{label} exited {completed.returncode}")
    return completed.stdout


def private(path, directory=False):
    info = path.lstat()
    kind = stat.S_ISDIR if directory else stat.S_ISREG
    if not kind(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise RuntimeError("The lease must be in the job's owner-only directory.")
    return path


def load_lease(job, leg):
    state = private(job / leg, directory=True)
    lease = json.loads(private(state / "lease.json").read_text())
    fixture = f"{NAMESPACE}-{leg}"
    if lease["fixture"] != fixture or lease["project"] != fixture or any(
        lease[role] != f"{fixture}-{role}" for role in ("gateway", "target")
    ):
        raise RuntimeError("The lease does not identify this fixture.")
    if type(lease["node"]) is not int or lease["node"] <= 0:
        raise RuntimeError("The lease must identify the target Node.")
    return state, lease


def guest(lease, role, *args):
    return run(["sudo", "-n", "incus", "--project", lease["project"], "exec", lease[role], "--", *args],
               f"{role} {args[0]}")


def gateway_probe(lease, leg, action):
    return json.loads(guest(
        lease, "gateway", "runuser", "-u", "orbit", "--",
        "env", "HOME=/home/orbit", "ORBIT_HOME=/home/orbit/.orbit",
        "php", "-d", "display_errors=0", "-d", "log_errors=0",
        lease["probe"], lease["source"], leg, action, str(lease["node"]),
    ))


def identity(lease):
    result = guest(
        lease, "gateway", "systemctl", "show", "orbit-agent-view.service", "orbit-websocket.service",
        "-p", "ActiveState", "-p", "InvocationID",
    )
    if result.count(b"ActiveState=active\n") != 2 or result.count(b"InvocationID=") != 2:
        raise RuntimeError("The authorized listener and one Reverb boot must already be active.")
    return hashlib.sha256(result).hexdigest()


def host_state(lease):
    return hashlib.sha256(guest(lease, "target", "bash", "-eu", "-c", HOST_STATE)).hexdigest()


def running_delivery(lease):
    observed = {}
    for service, (field, installed, expected) in DELIVERY.items():
        pid = guest(lease, "target", "systemctl", "show", f"{service}.service", "-p", "MainPID", "--value").decode().strip()
        if not re.fullmatch(r"[1-9][0-9]*", pid):
            raise RuntimeError(f"The pinned {service} must be running.")
        files = guest(lease, "target", "sha256sum", installed, f"/proc/{pid}/exe").decode().splitlines()
        if [line.split()[0] for line in files] != [expected, expected]:
            raise RuntimeError(f"The installed and running {service} must match the delivery.")
        observed[field] = expected
    return observed


def journal_rows(raw):
    # The executor writes both a leading and a trailing newline around each record.
    return [json.loads(line) for line in raw.splitlines() if line.strip()]


def qualify(lease, leg):
    pin = guest(lease, "gateway", "runuser", "-u", "orbit", "--",
                "git", "-C", lease["source"], "rev-parse", "HEAD").decode().strip()
    if pin != (STOCK if leg == "php" else lease["candidate"]):
        raise RuntimeError("The Gateway release does not match the selected source pin.")
    if leg == "rust":
        unit = lease["worker_unit"]
        if not re.fullmatch(r"[a-zA-Z0-9_.@-]+[.]service", unit):
            raise RuntimeError("The lease must identify the private worker unit.")
        pid = guest(lease, "gateway", "systemctl", "show", unit, "-p", "MainPID", "--value").decode().strip()
        if not re.fullmatch(r"[1-9][0-9]*", pid):
            raise RuntimeError("The private worker must already be running.")
        binary = guest(lease, "gateway", "sha256sum", f"/proc/{pid}/exe").decode().split()[0]
        if binary != lease["binary_sha256"]:
            raise RuntimeError("The sidecar does not match the released ELF.")
    else:
        binary = None

    guest(lease, "target", "systemctl", "is-active", "orbit-agent.service", "orbit-executor.service")
    guest(lease, "target", "test", "-S", "/run/orbit-executor.sock")
    enabled = guest(lease, "target", "cat", "/etc/orbit/executor/enabled").decode().splitlines()
    if "proof" not in (line.split("#", 1)[0].strip() for line in enabled):
        raise RuntimeError("The enrolled executor must already allow the proof action.")
    facts = gateway_probe(lease, leg, "qualify")
    pinned_node = guest(lease, "target", "cat", "/etc/orbit/executor/node").decode().strip()
    pinned_keys = guest(lease, "target", "cat", "/etc/orbit/executor/gateway.pub").split()
    if pinned_node != str(lease["node"]) or len(pinned_keys) != 1:
        raise RuntimeError("Expected the enrolled target and one throwaway key.")
    if hashlib.sha256(base64.b64decode(pinned_keys[0], validate=True)).hexdigest() != facts.pop("key_fingerprint"):
        raise RuntimeError("The already pinned executor key differs from the Gateway's fixture key.")
    return facts | {
        "reverb_listener": identity(lease),
        "host_state": host_state(lease),
        "source": pin,
        "binary_sha256": binary,
    } | running_delivery(lease)


def act(state, lease, leg):
    before = json.loads(private(state / "before.json").read_text())
    with (state / "act.started").open("x"):
        pass
    if identity(lease) != before["reverb_listener"] or host_state(lease) != before["host_state"]:
        raise RuntimeError("Fixture changed after qualification.")
    facts = gateway_probe(lease, leg, "act")
    op = facts["operation"]
    if not isinstance(op, int) or op <= 0:
        raise RuntimeError("The helper did not return an Operation ID.")
    with (state / "gateway-observation.json").open("x") as output:
        json.dump(facts, output)
    # Keep journal rows and nonce bytes in memory. Swamp sees only counts and the boolean match.
    raw = guest(lease, "target", "cat", "/var/lib/orbit/executor/journal")
    try:
        rows = journal_rows(raw)
    except (ValueError, UnicodeError) as error:
        raise RuntimeError("The executor journal contained an unreadable nonblank record.") from error
    matching = [row for row in rows if row.get("operation") == str(op)]
    completions = [row for row in matching if row["record"] == "done"]
    opens = [row for row in matching if row["record"] == "open"]
    return facts | {
        "source": before["source"],
        "binary_sha256": before["binary_sha256"],
        "executor_sha256": before["executor_sha256"],
        "observer_sha256": before["observer_sha256"],
        "journal_open": len(opens),
        "journal_done": len(completions),
        "journal_matches": len(completions) == 1 and len(opens) == 1 and all(
            row.get("action") == "proof.noop" and row.get("target") == str(facts["node"])
            and hashlib.sha256(row["nonce"].encode()).hexdigest() == facts["nonce_sha256"]
            for row in opens + completions
        ) and completions[0].get("outcome") == {"status": "done"},
        "stable_reverb_listener": identity(lease) == before["reverb_listener"],
        "unchanged_host": host_state(lease) == before["host_state"],
    }


def cleanup(state, lease):
    retire = private(state / "retire")
    run([str(retire), lease["fixture"]], "retire disposable fixture")
    guests = json.loads(run(["sudo", "-n", "incus", "list", "--all-projects", "--format", "json"],
                            "list fixture guests"))
    projects = json.loads(run(["sudo", "-n", "incus", "project", "list", "--format", "json"],
                              "list fixture projects"))
    links = json.loads(run(["ip", "-j", "link", "show"], "list fixture bridge"))
    left = sum(guest["name"] in (lease["gateway"], lease["target"]) for guest in guests)
    bridge = "ep10ca-p" if lease["fixture"].endswith("-php") else "ep10ca-r"
    return {
        "fixture": lease["fixture"],
        "fixture_guests_left": left,
        "fixture_project_left": any(project["name"] == lease["project"] for project in projects),
        "fixture_bridge_left": any(link["ifname"] == bridge for link in links),
    }


def main():
    os.umask(0o077)
    job, leg, action = sys.argv[1:]
    if leg not in ("php", "rust"):
        raise RuntimeError("Expected the PHP or Rust leg.")
    state, lease = load_lease(private(Path(job), directory=True), leg)
    if action == "qualify":
        result = qualify(lease, leg)
        with (state / "before.json").open("x") as output:
            json.dump(result, output)
        result = {"ready": result["ready"], "serving_reverb": result["serving_reverb"], "source": result["source"]}
    elif action == "act":
        result = act(state, lease, leg)
    elif action == "cleanup":
        result = cleanup(state, lease)
    else:
        raise RuntimeError("Expected qualify, act or cleanup.")
    print(json.dumps(result, separators=(",", ":"), sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as error:
        print(str(error), file=sys.stderr)
        sys.exit(1)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"Executor proof fixture failed: {type(error).__name__}.", file=sys.stderr)
        sys.exit(1)
