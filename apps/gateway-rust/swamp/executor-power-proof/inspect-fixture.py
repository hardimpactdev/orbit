#!/usr/bin/env python3
"""Read-only placement and workload gate for the owned power-proof fixture."""

import json
import os
from pathlib import Path
import stat
import subprocess
import sys

NAMESPACE = "executor-power-proof-4225-10ca914a"
PROJECTS = ("orbit-instances", "orbit-instances-nested")

GATEWAY_READ = """
import json, pathlib, sqlite3, sys
db, node, instance = sys.argv[1:]
uri = pathlib.Path(db).as_uri() + '?mode=ro'
with sqlite3.connect(uri, uri=True) as db:
    db.row_factory = sqlite3.Row
    row = db.execute('''
        SELECT i.name, i.status, r.container_name, r.incus_project, r.clone_source_instance_id, r.t3_port
        FROM instances i JOIN instance_runtimes r ON r.instance_id = i.id
        JOIN nodes n ON n.id = r.node_id
        WHERE i.id = ? AND i.node_id = ? AND r.node_id = i.node_id AND n.status = 'active'
    ''', (int(instance), int(node))).fetchone()
print(json.dumps(dict(row) if row else None))
"""

TARGET_READ = r"""
import json, pathlib, re, subprocess, sys
project, instance = sys.argv[1:]
container = 'instance-' + instance
def incus(*args):
    return subprocess.run(['incus', '--project', project, *args], check=True,
                          capture_output=True, timeout=6).stdout
data = json.loads(incus('query', '/1.0/instances/' + container + '/state'))
state = data.get('metadata', data)
if state['status'] != 'Running' or int(state['pid']) <= 0:
    raise SystemExit('The owned power clone must be running.')
pid = int(state['pid'])
cgroup = next(line[3:] for line in pathlib.Path(f'/proc/{pid}/cgroup').read_text().splitlines()
              if line.startswith('0::'))
root = pathlib.Path('/sys/fs/cgroup') / cgroup.lstrip('/')
swap = any(int(row.split()[2]) > 0 for row in pathlib.Path('/proc/swaps').read_text().splitlines()[1:])
accounted = (root/'memory.swap.max').is_file() and (root/'memory.swap.current').is_file()
commands = incus('exec', container, '--', 'ps', '-eo', 'args=').decode().splitlines()
def running(name):
    return any(re.search(r'(?:^|[ /])' + name + r'(?:\s|$)', command) for command in commands)
base = pathlib.Path('/var/lib/orbit/executor/power') / instance
marker = pathlib.Path('/data/caddy/orbit/hibernation') / f'app-instance-{instance}.asleep'
clean = not marker.exists() and all(not (base/file).exists() for file in ('plan.json','limits.json','receipt.json'))
print(json.dumps({'running':True, 'swap_backed':swap and accounted,
                  't3':running('t3'), 'vite':running('vite'), 'clean_before_sleep':clean}))
"""


def command(args, label):
    result = subprocess.run(args, capture_output=True, timeout=15, check=False)
    if result.returncode:
        raise RuntimeError(f"{label} exited {result.returncode}")
    return result.stdout


def owner_only(path, kind):
    mode = path.lstat()
    if not kind(mode.st_mode) or mode.st_uid != os.getuid() or mode.st_mode & 0o077:
        raise RuntimeError("The power proof lease and cleanup must be owner-only.")
    return path


def load_lease(job, leg):
    directory = owner_only(job / leg, stat.S_ISDIR)
    path = owner_only(directory / "lease.json", stat.S_ISREG)
    lease = json.loads(path.read_text())
    for key in ("node", "instance"):
        if type(lease[key]) is not int or lease[key] <= 0:
            raise RuntimeError(f"The lease requires a numeric {key} ID.")
    expected = f"{NAMESPACE}-{leg}"
    if lease["project"] != expected or not all(lease[role] == f"{expected}-{role}" for role in ("gateway", "target")):
        raise RuntimeError("The lease must name the dedicated power-proof project and guests.")
    if not Path(lease["database"]).is_absolute():
        raise RuntimeError("The lease must name the owned Gateway SQLite file.")
    return lease


def inspect(job, leg):
    expected = f"{NAMESPACE}-{leg}"
    projects = json.loads(command(["incus", "project", "list", "--format", "json"], "Incus projects"))
    if not any(project["name"] == expected for project in projects):
        return {"ready": False, "leg": leg, "reason": "owned_fixture_project_missing", "project": expected}
    inventory = json.loads(command(["incus", "list", "--all-projects", "--format", "json"], "Incus inventory"))
    guests = {guest["name"] for guest in inventory if guest["project"] == expected}
    missing = [f"{expected}-{role}" for role in ("gateway", "target") if f"{expected}-{role}" not in guests]
    if missing:
        return {"ready": False, "leg": leg, "reason": "owned_fixture_guests_missing", "missing_guests": missing}
    if not (job / leg / "lease.json").is_file():
        return {"ready": False, "leg": leg, "reason": "owned_clone_lease_missing"}
    lease = load_lease(job, leg)
    retire = job / leg / "retire"
    if not retire.is_file() or not os.access(owner_only(retire, stat.S_ISREG), os.X_OK):
        return {"ready": False, "leg": leg, "reason": "owned_fixture_cleanup_missing"}

    def guest(role, script, *args):
        return json.loads(command(["incus", "--project", expected, "exec", lease[role],
                                   "--", "python3", "-B", "-c", script, *args], f"{role} qualification"))

    binding = guest("gateway", GATEWAY_READ, lease["database"], str(lease["node"]), str(lease["instance"]))
    if (
        not binding
        or binding["name"] == "default"
        or binding["status"] != "active"
        or binding["incus_project"] not in PROJECTS
        or binding["container_name"] != f'instance-{lease["instance"]}'
        or not binding["clone_source_instance_id"]
        or not binding["t3_port"]
    ):
        return {"ready": False, "leg": leg, "reason": "qualified_clone_binding_missing"}
    observed = guest("target", TARGET_READ, binding["incus_project"], str(lease["instance"]))
    return {"ready": all(observed.values()), "leg": leg, "fixture": expected,
            "node": lease["node"], "instance": lease["instance"], **observed}


def main():
    _, *args = sys.argv
    requested = args[1:]
    if len(requested) != 1 or requested[0] not in ("php", "rust"):
        raise SystemExit("Usage: inspect-fixture.py JOB php|rust")
    job = owner_only(Path(args[0]), stat.S_ISDIR)
    legs = [inspect(job, requested[0])]
    print(json.dumps({"scope": "fixture-sleep-one-order", "legs": legs}, sort_keys=True))
    return int(not all(leg["ready"] for leg in legs))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"Power fixture inspection failed: {type(error).__name__}.", file=sys.stderr)
        sys.exit(1)
