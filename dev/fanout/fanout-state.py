#!/usr/bin/env python3
"""The host-side records of the Omega fan-out base and its clones (dev/fanout/omega-base.sh, dev/fanout/omega-clone.sh).

Copied from orbit-omega-panel-old scripts/migration-state.py (the migration weekend). Changed: a snapshot row records the
orbit-omega commit and the runtime (no Orbit branch), and the idle check asks for what an Omega base holds.

Two JSON files in the state folder (default /var/lib/orbit-migration/omega on each host):

  base.json    the base snapshots, newest last:
               {"base": "omega-base", "newest": "<snapshot>", "snapshots": [{"name", "omega_sha", "omega_branch", "created",
                "runtime_id", "runtime_commit", "tooling", "inner_base", "health", "source"}, ...]}
  clones.json  the clones that omega-clone.sh made: {"clones": {"<name>": {"address", "base", "snapshot", "created"}}}

The shell scripts hold the host lock for base changes and clone admission. Registry updates also take <state>/clones.lock.
Each write goes to a temp file first and is renamed into place, so a reader never sees half a file.

Commands (all print to stdout; errors go to stderr with exit 1):
  manifest-add <state> <base> <name> <omega_sha> <omega_branch> <created> [<extras-json>]
  manifest-adopt <state> <base> <snapshot>...    add existing snapshots the manifest does not know
  manifest-newest <state>                        the newest snapshot's name, or nothing
  manifest-get <state> <name>                    the snapshot's record as JSON, or nothing
  manifest-drop <state> <name>...                remove pruned snapshots from the manifest
  idle-check <state> <name> <omega_head> <tooling>
                                                 exit 0 with no output when snapshot <name> needs no refresh; else exit 1
                                                 with why
  prune <state> <keep> <existing-csv> <in-use-csv>
  registry-add <state> <name> <address> <base> <snapshot> <created>
  registry-remove <state> <name>
  registry-addresses <state>                     every address the registry holds, one per line
  registry-snapshots <state>                     every snapshot a registered clone was made from, one per line
  registry-list <state>                          name<TAB>address<TAB>base/snapshot<TAB>created, one clone per line
"""

import fcntl
import json
import os
import sys
import tempfile


def load(path, empty):
    try:
        with open(path) as f:
            data = json.load(f)
    except FileNotFoundError:
        return empty
    except json.JSONDecodeError as error:
        sys.exit(f"fanout-state: {path} is not valid JSON ({error}); fix or remove it")
    return data if isinstance(data, dict) else empty


def save(path, data):
    folder = os.path.dirname(path) or "."
    fd, tmp = tempfile.mkstemp(dir=folder, prefix=".tmp-", suffix=".json")
    with os.fdopen(fd, "w") as f:
        json.dump(data, f, indent=2, sort_keys=False)
        f.write("\n")
    os.chmod(tmp, 0o664)
    os.replace(tmp, path)


def manifest_path(state):
    return os.path.join(state, "base.json")


def registry_path(state):
    return os.path.join(state, "clones.json")


def manifest(state):
    data = load(manifest_path(state), {})
    data.setdefault("snapshots", [])
    return data


def ordered(data):
    """Snapshots oldest first: by created, then by name (an adopted snapshot has its incus creation time or none)."""
    return sorted(data["snapshots"], key=lambda s: (s.get("created") or "", s["name"]))


def write_manifest(state, data):
    rows = ordered(data)
    data["snapshots"] = rows
    data["newest"] = rows[-1]["name"] if rows else None
    save(manifest_path(state), data)


EXTRAS = ("runtime_id", "runtime_commit", "tooling", "inner_base", "health", "source")


def cmd_manifest_add(state, base, name, omega_sha, omega_branch, created, extras=None):
    data = manifest(state)
    data["base"] = base
    data["snapshots"] = [s for s in data["snapshots"] if s["name"] != name]
    row = {"name": name, "omega_sha": omega_sha, "omega_branch": omega_branch, "created": created}
    if extras:
        try:
            more = json.loads(extras)
        except json.JSONDecodeError as error:
            sys.exit(f"fanout-state: manifest-add: the extras are not JSON ({error})")
        row.update({k: more[k] for k in EXTRAS if k in more})
    data["snapshots"].append(row)
    write_manifest(state, data)


def cmd_manifest_adopt(state, base, *names):
    data = manifest(state)
    data.setdefault("base", base)
    known = {s["name"] for s in data["snapshots"]}
    for entry in names:
        name, _, created = entry.partition("@")
        if name.startswith("base-") and name not in known:
            data["snapshots"].append({"name": name, "omega_sha": None, "omega_branch": None, "created": created or None})
    write_manifest(state, data)


def cmd_manifest_newest(state):
    rows = ordered(manifest(state))
    if rows:
        print(rows[-1]["name"])


def cmd_manifest_get(state, name):
    for s in manifest(state)["snapshots"]:
        if s["name"] == name:
            print(json.dumps(s))


def cmd_manifest_drop(state, *names):
    data = manifest(state)
    data["snapshots"] = [s for s in data["snapshots"] if s["name"] not in names]
    write_manifest(state, data)


def idle_problems(row, omega_head, tooling):
    """Why snapshot `row` is not current, as a list (empty when it is). Pure."""
    if row is None:
        return ["the newest snapshot is not in the manifest"]
    problems = []
    if row.get("omega_sha") != omega_head:
        problems.append(f"omega {str(row.get('omega_sha'))[:12]} != head {omega_head[:12]}")
    if not row.get("tooling"):
        problems.append("no tooling digest recorded")
    elif row.get("tooling") != tooling:
        problems.append("the fan-out scripts changed")
    if not row.get("inner_base"):
        problems.append("no inner base recorded")
    if not row.get("runtime_id"):
        problems.append("no runtime recorded")
    if row.get("health") != "ok":
        problems.append(f"inner Gateway health {row.get('health') or 'unrecorded'}")
    return problems


def cmd_idle_check(state, name, omega_head, tooling):
    row = next((s for s in manifest(state)["snapshots"] if s["name"] == name), None)
    problems = idle_problems(row, omega_head, tooling)
    if problems:
        print("; ".join(problems))
        sys.exit(1)


def split_csv(text):
    return [part for part in text.split(",") if part]


def cmd_prune(state, keep, existing_csv, in_use_csv):
    keep = int(keep)
    if keep < 1:
        sys.exit("fanout-state: keep at least 1 snapshot")
    existing = [n for n in split_csv(existing_csv) if n.startswith("base-")]
    in_use = set(split_csv(in_use_csv))
    created = {s["name"]: s.get("created") or "" for s in manifest(state)["snapshots"]}
    # Oldest first; a snapshot the manifest does not know sorts by name among the others.
    rows = sorted(existing, key=lambda n: (created.get(n, ""), n))
    for name in rows[:-keep] if len(rows) > keep else []:
        if name not in in_use:
            print(name)


def registry(state):
    data = load(registry_path(state), {})
    data.setdefault("clones", {})
    return data


def cmd_registry_add(state, name, address, base, snapshot, created):
    data = registry(state)
    data["clones"][name] = {"address": address, "base": base, "snapshot": snapshot, "created": created}
    save(registry_path(state), data)


def cmd_registry_remove(state, name):
    data = registry(state)
    if data["clones"].pop(name, None) is not None:
        save(registry_path(state), data)


def cmd_registry_addresses(state):
    for row in registry(state)["clones"].values():
        if row.get("address"):
            print(row["address"])


def cmd_registry_snapshots(state):
    for row in registry(state)["clones"].values():
        if row.get("snapshot"):
            print(row["snapshot"])


def cmd_registry_list(state):
    for name, row in sorted(registry(state)["clones"].items()):
        print("\t".join([name, row.get("address", ""), f"{row.get('base', '')}/{row.get('snapshot', '')}", row.get("created", "")]))


COMMANDS = {
    "manifest-add": (cmd_manifest_add, (6, 7)),
    "manifest-adopt": (cmd_manifest_adopt, None),
    "manifest-newest": (cmd_manifest_newest, 1),
    "manifest-get": (cmd_manifest_get, 2),
    "manifest-drop": (cmd_manifest_drop, None),
    "idle-check": (cmd_idle_check, 4),
    "prune": (cmd_prune, 4),
    "registry-add": (cmd_registry_add, 6),
    "registry-remove": (cmd_registry_remove, 2),
    "registry-addresses": (cmd_registry_addresses, 1),
    "registry-snapshots": (cmd_registry_snapshots, 1),
    "registry-list": (cmd_registry_list, 1),
}


def main(argv):
    if len(argv) < 2 or argv[1] not in COMMANDS:
        sys.exit(__doc__)
    fn, count = COMMANDS[argv[1]]
    args = argv[2:]
    counts = count if isinstance(count, tuple) else (count,)
    if (count is not None and len(args) not in counts) or (count is None and not args):
        sys.exit(f"fanout-state: {argv[1]}: wrong number of arguments (see --help)")
    if argv[1] in {"registry-add", "registry-remove"}:
        with open(os.path.join(args[0], "clones.lock"), "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            fn(*args)
    else:
        fn(*args)


if __name__ == "__main__":
    main(sys.argv)
