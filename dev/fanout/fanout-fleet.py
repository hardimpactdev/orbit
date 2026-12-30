#!/usr/bin/env python3
"""The inner fleet's nodes and roles, through the inner Hub's API. Runs as root in a base or clone (the container that
holds the inner fleet), where `incus` reaches the inner guests. API requests run from the registered serving guest.

  fanout-fleet.py join    brings every app node to the joined state: the Hub's agent on the node first (an older agent
                          publishes on subjects the Hub's NATS permissions refuse), then the end of any Operation
                          still running on it, node:add when the Hub does not know it (or when it stays offline:
                          offline+force node:remove, then node:add again), and each of its roles active (node:role:add
                          for every role that is not). Idempotent: a joined fleet changes nothing. With --defer-prune the
                          outer orbit-agent runs it: that has put the agent on every node itself, converges and
                          collects after it, and may predate the shared mount, so join changes no node's
                          /opt/orbit-agent.
  fanout-fleet.py agents  every joined node runs the Hub's agent from the shared read-only /opt/orbit-agent
                          (`orbit-runtime-refresh agents`), and is online with it. orbit-clone.sh runtime and refresh run
                          it after a new runtime.
  fanout-fleet.py converge
                          caps the journal of the Hub's guest and every app node (as `journals`), then one full
                          node.converge of every app node (POST /nodes/converge with `full`), so every role runs with the
                          current agent's steps and settings, then `apt-get clean` in every guest. Exits 1 when a step
                          fails, naming the guest. orbit-base.sh refresh runs it after join.
  fanout-fleet.py journals
                          only converge's journal cap, which needs no healthy Hub: wait_fleet (fanout-common.sh) runs it to
                          free the inner volume when the Hub does not come up. A settled guest changes nothing.
  fanout-fleet.py check   one line per node: online, agent, roles, then the Hub's database and what the runtime runs on (its
                          message bus, or NATS in a runtime without one), then the running-binary attestation. Exits 1 when a
                          node is offline, a role is not active, the Hub is not ready within a minute, or the attestation fails.
  fanout-fleet.py attest [--json] [node...]
                          running-binary attestation: the SHA-256 of /proc/<MainPID>/exe of orbit-hub.service in the
                          gateway guest against its staged /opt/orbit-runtime/current/bin/orbit-hub, of its orbit-bus.service
                          likewise when the runtime has an orbit-bus, and of
                          orbit-agent.service on each participating node (every app node by default) against the Hub's
                          /opt/orbit-agent/current/bin/orbit-agent. A matching VERSION or `current` symlink proves nothing
                          about the process that runs. Exits 0 when every process runs its expected binary, 10 when one runs
                          a stale binary, 12 when the evidence is unobservable (MainPID 0, no /proc/<pid>/exe, no staged
                          binary): an infrastructure failure, never a product result. --json prints the evidence as JSON.

The nodes, addresses and roles are the inner fleet's (dev/fanout/README.md): app-dev with app-dev, database and websocket;
app-prod with app-prod. Their Instance containers use the node's own proxy (its HTTP_PROXY) as `instance_proxy`.
"""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
import re
import json
import subprocess
import sys
import time

API = "http://10.232.2.11:8080/api/v1"
HUB_GUEST = "gateway"
AGENT = "/opt/orbit-agent"
RUNTIME_REFRESH = "/usr/local/sbin/orbit-runtime-refresh"
RUNTIME = "/opt/orbit-runtime"
HUB_UNIT = "orbit-hub.service"
BUS_UNIT = "orbit-bus.service"
BUS = f"{RUNTIME}/current/bin/orbit-bus"
AGENT_UNIT = "orbit-agent.service"
EXIT_STALE = 10
EXIT_UNOBSERVABLE = 12
NODES = {
    "app-dev": {"host": "10.232.2.12", "roles": ["app-dev", "database", "websocket"]},
    "app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]},
}
ONLINE_WAIT = 90
HUB_WAIT = 60
REMOVE_WAIT = 5 * 60
ROLE_WAIT = 45 * 60
POLL_INTERVAL = 2
REMOVAL_RECORD_GUARDS = frozenset({
    "node.has_instances",
    "node.has_database_servers",
    "node.has_routes",
    "node.has_firewall_rules",
    "node.has_processes",
})


def say(text):
    print(f"[fanout-fleet] {text}", flush=True)


def guest(name, *argv, check=True, input_text=None):
    return subprocess.run(["incus", "exec", name, "--", *argv], capture_output=True, text=True, check=check,
                          input=input_text, stdin=subprocess.DEVNULL if input_text is None else None)


def api(method, path, body=None):
    args = ["curl", "--silent", "--show-error", "--noproxy", "*", "--max-time", "30",
            "--request", method, "--write-out", "\n%{http_code}"]
    if body is not None:
        args += ["--header", "Content-Type: application/json", "--data-binary", "@-"]
    response = guest(HUB_GUEST, *args, API + path, input_text=json.dumps(body) if body is not None else None)
    raw, _, status = response.stdout.rpartition("\n")
    if not raw:
        return int(status), None
    try:
        return int(status), json.loads(raw)
    except json.JSONDecodeError:
        return int(status), raw


def api_error_summary(res):
    if isinstance(res, dict) and isinstance(res.get("error"), dict):
        err = res["error"]
        code = err.get("code") or "error"
        msg = err.get("message") or ""
        details = err.get("details")
        text = f"{code}: {msg}" if msg else code
        if details:
            text += f" ({details})"
        return code, text
    return None, str(res)


def follow(op, bound, what, *, must_succeed=True):
    """Polls an Operation until it ends. Exits when it does not succeed, unless must_succeed is False."""
    started = time.monotonic()
    while True:
        status, body = api("GET", f"/operations/{op}")
        if status != 200 or not isinstance(body, dict) or not isinstance(body.get("data"), dict):
            _, summary = api_error_summary(body)
            sys.exit(f"{what}: GET /operations/{op} answered {status}: {summary}")
        data = body["data"]
        if data["status"] not in ("running", "pending"):
            secs = time.monotonic() - started
            if data["status"] != "succeeded":
                detail = " ".join(str(x) for x in (data.get("error_code"), data.get("error")) if x) or "no error detail"
                if must_succeed:
                    sys.exit(f"{what}: {data['kind']} {data['status']} after {secs:.0f}s: {detail}")
                say(f"{what}: {data['kind']} {data['status']} after {secs:.0f}s: {detail}")
                return data
            say(f"{what}: {data['kind']} succeeded in {secs:.0f}s")
            return data
        elapsed = time.monotonic() - started
        remaining = bound - elapsed
        if remaining <= 0:
            sys.exit(f"{what}: Operation {op} still running after {bound}s")
        poll = data.get("poll_after_seconds")
        delay = POLL_INTERVAL if poll is None else poll
        if elapsed < 10:
            delay = min(delay, 0.25)
        if delay > 0:
            time.sleep(min(delay, remaining))


def node(name):
    status, body = api("GET", f"/nodes/{name}")
    if status == 404:
        return None
    if status != 200:
        sys.exit(f"GET /nodes/{name}: {status} {body}")
    return body["data"]


def wait_online(name, bound, *, after=None):
    started = time.monotonic()
    while True:
        n = node(name)
        if n and n.get("online"):
            if after is None:
                return n
            try:
                if datetime.fromisoformat(n["last_seen"]) > after:
                    return n
            except (KeyError, TypeError, ValueError):
                pass
        if time.monotonic() - started >= bound:
            return n if after is None else None
        time.sleep(2)


def settle(name):
    """Waits until no Operation runs on the node (its own, or a converge of several nodes): one a stopped join left
    behind holds the node, and the Hub refuses node:add and node:role:add while it runs (operation.target_busy). Its
    outcome does not matter; join checks the node's state afterwards."""
    waited = False
    for scope in (name, "*"):
        status, res = api("GET", f"/operations?status=running&node={scope}&limit=50")
        if status != 200 or not isinstance(res, dict) or not isinstance(res.get("data"), list):
            _, summary = api_error_summary(res)
            sys.exit(f"{name}: GET /operations answered {status}: {summary}")
        for op in res["data"]:
            # Only a multi-node `node.converge` holds node locks under `*`; long-lived Hub-wide work like
            # `provider.rollout` holds no node (each node's own change runs under `node=name`).
            if scope == "*" and op.get("kind") != "node.converge":
                continue
            waited = True
            say(f"{name}: waiting for the running {op['kind']} {op['id']}")
            follow(op["id"], ROLE_WAIT, f"{name} earlier {op['kind']}", must_succeed=False)
    return waited


def has_user(name, user):
    return guest(name, "id", "-u", user, check=False).returncode == 0


def add(name):
    spec = NODES[name]
    fingerprint = guest(name, "ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub").stdout.split()[1]
    proxy = guest(name, "sh", "-c", "printf %s \"$HTTP_PROXY\"").stdout.strip()
    # A node that was joined before closed root login: the bootstrap logs in as the login user and uses sudo.
    user = "orbit" if has_user(name, "orbit") else "root"
    body = {"name": name, "host": spec["host"], "wireguard_ip": spec["host"],
            "ssh_host_fingerprint": fingerprint, "ssh_user": user}
    if proxy:
        body["instance_proxy"] = proxy
    status, res = api("POST", "/nodes", body)
    if status != 202:
        sys.exit(f"{name}: node:add answered {status}: {res}")
    say(f"{name}: node:add as {user}, instance_proxy {proxy or 'none'}")
    follow(res["data"]["id"], 15 * 60, f"{name} node:add")


def remove_body(node_state, *, offline=None, force=None):
    """Request body DELETE /nodes/{name} needs for this node state.

    Offline removal requires {"offline": True, "force": True}; online removal of a node with roles
    requires {"force": True}; an online node without roles needs no flags.
    """
    if offline is None:
        offline = not bool(node_state and node_state.get("online"))
    if offline:
        return {"offline": True, "force": True}
    if force is None:
        force = bool(node_state and node_state.get("roles"))
    if force:
        return {"force": True}
    return None


def remove(name, node_state=None, *, offline=None, force=None):
    if node_state is None and (offline is None or (not offline and force is None)):
        node_state = node(name)
        if node_state is None:
            return
    body = remove_body(node_state, offline=offline, force=force)
    flags = ", ".join(k for k, v in (body or {}).items() if v) or "none"
    say(f"{name}: node:remove ({flags})")
    status, res = api("DELETE", f"/nodes/{name}", body)
    if status == 202:
        if not isinstance(res, dict) or not isinstance(res.get("data"), dict) or not res["data"].get("id"):
            sys.exit(f"{name}: node:remove answered 202 without an Operation id: {res}")
        follow(res["data"]["id"], REMOVE_WAIT, f"{name} node:remove")
        return
    if status in (200, 204, 404):
        return
    code, summary = api_error_summary(res)
    if code in REMOVAL_RECORD_GUARDS:
        sys.exit(f"{name}: node:remove refused ({summary}); remove those records from {name} before re-joining")
    sys.exit(f"{name}: node:remove refused (HTTP {status}: {summary})")


# Pin the staged file across hashing and stat. A replaced symlink must never
# let a digest from one inode stand in for another process's executable.
INSPECT = r"""
hash_file() {
    line=$(sha256sum "$1") && printf '%s' "${line%% *}"
}
unit=$1
staged=$2
agent=$3
version=$(readlink "$4")
pid=$(systemctl show -p MainPID --value "$unit") || pid=
staged_hash=
live=
exe=
case "$pid" in
    ''|0|*[!0-9]*) ;;
    *) exe=/proc/$pid/exe ;;
esac
{
    staged_hash=$(hash_file /proc/self/fd/3)
    if [ -n "$exe" ] && [ -n "$staged_hash" ] &&
       file_id=$(stat -Lc '%d:%i' /proc/self/fd/3) && [ -n "$file_id" ] &&
       live_id=$(stat -Lc '%d:%i' "$exe") && [ "$file_id" = "$live_id" ]; then
        live=$staged_hash
    fi
} 3<"$staged" || :
# Missing local stage still permits attestation against the Hub.
if [ -n "$exe" ] && [ -z "$live" ]; then live=$(hash_file "$exe"); fi
if [ "$agent" = "$staged" ]; then agent_hash=$staged_hash; else agent_hash=$(hash_file "$agent"); fi
printf '%s\n' "$version" "$agent_hash" "$staged_hash" "$pid" "$live"
"""


def inspect_guest(name):
    unit = HUB_UNIT if name == HUB_GUEST else AGENT_UNIT
    agent = f"{AGENT}/current/bin/orbit-agent"
    staged = f"{RUNTIME}/current/bin/orbit-hub" if name == HUB_GUEST else agent
    found = inspect_unit(name, unit, staged, agent)
    if name == HUB_GUEST and has_bus():
        found["bus"] = inspect_unit(name, BUS_UNIT, BUS, agent)
    return found


def has_bus():
    """Whether the runtime has a message bus. One from before it runs on NATS alone."""
    return guest(HUB_GUEST, "test", "-x", BUS, check=False).returncode == 0


def inspect_unit(name, unit, staged, agent):
    result = guest(name, "sh", "-c", INSPECT, "inspect", unit, staged, agent, f"{AGENT}/current", check=False)
    fields = result.stdout.splitlines() if result.returncode == 0 else []
    version, agent_hash, staged_hash, raw, live = fields if len(fields) == 5 else [""] * 5

    def digest(value):
        return value if re.fullmatch("[0-9a-f]{64}", value) else None

    pid = int(raw) if re.fullmatch("[0-9]{1,10}", raw) else None
    problem = None
    if pid is None:
        problem = f"systemctl show -p MainPID {unit} failed: {result.stderr.strip() or 'invalid response'}"
    elif pid == 0:
        problem = f"{unit} has MainPID 0 (no running process)"
    elif not digest(live):
        problem = f"cannot hash /proc/{pid}/exe of {unit}"
    return {"agent": (version or None, digest(agent_hash)), "staged": digest(staged_hash),
            "pid": pid, "digest": digest(live) if pid else None, "problem": problem}


def inspect_fleet(nodes):
    names = [HUB_GUEST, *nodes]
    with ThreadPoolExecutor(max_workers=3) as pool:
        return dict(zip(names, pool.map(inspect_guest, names)))


def attest(nodes=None, *, observations=None):
    """Running-binary attestation of the Hub and each participating Orbit Agent. Returns (exit code, evidence)."""
    observations = observations or inspect_fleet(nodes or NODES)
    hub_expected = observations[HUB_GUEST]["staged"]
    agent_expected = observations[HUB_GUEST]["agent"][1]
    targets = [(HUB_GUEST, "hub", HUB_UNIT, hub_expected, f"{RUNTIME}/current/bin/orbit-hub", observations[HUB_GUEST])]
    if bus := observations[HUB_GUEST].get("bus"):
        targets.append((HUB_GUEST, "bus", BUS_UNIT, bus["staged"], BUS, bus))
    targets += [(name, "technician", AGENT_UNIT, agent_expected, f"{AGENT}/current/bin/orbit-agent", observations[name])
                for name in (nodes or list(NODES))]
    processes = []
    for name, role, unit, expected, staged, running in targets:
        if expected is None:
            status, problem = "unobservable", f"no staged {staged} in {HUB_GUEST} to compare with"
        elif running["digest"] is None:
            status, problem = "unobservable", running["problem"]
        elif running["digest"] != expected:
            status, problem = "stale", f"runs {running['digest']}, expected {expected}"
        else:
            status, problem = "ok", None
        processes.append({"guest": name, "role": role, "unit": unit, "pid": running["pid"],
                          "running_sha256": running["digest"], "expected_sha256": expected,
                          "status": status, "problem": problem})
    statuses = {p["status"] for p in processes}
    if "unobservable" in statuses:
        code, failure = EXIT_UNOBSERVABLE, "infrastructure: running-binary evidence unobservable"
    elif "stale" in statuses:
        code, failure = EXIT_STALE, "infrastructure: a running process executes a stale binary"
    else:
        code, failure = 0, None
    return code, {"ok": code == 0, "failure": failure, "processes": processes}


def attest_lines(evidence):
    for p in evidence["processes"]:
        tag = {"ok": "ok  ", "stale": "FAIL", "unobservable": "INFRA"}[p["status"]]
        what = f"{p['guest']:<9} {p['unit']}"
        if p["status"] == "ok":
            yield f"{tag}  {what} pid {p['pid']} runs {p['running_sha256'][:12]} (staged)"
        elif p["status"] == "stale":
            yield (f"{tag}  {what} pid {p['pid']} runs a stale binary {p['running_sha256'][:12]}, staged "
                   f"{p['expected_sha256'][:12]} (the symlink or VERSION may match; restart the unit)")
        else:
            yield f"{tag} {what}: {p['problem']}: infrastructure failure, not a product result"


def share_agents():
    """Every node mounts the Hub's agent folder and runs its current agent. Returns, for each node that changed, a time at
    which its old agent had stopped, and whether a node was converted from its own folder."""
    done = subprocess.run([RUNTIME_REFRESH, "agents", *NODES], capture_output=True, text=True, stdin=subprocess.DEVNULL)
    if done.returncode:
        sys.exit(done.stderr.strip() or f"{RUNTIME_REFRESH} agents failed: exit {done.returncode}")
    moved, converted = {}, False
    for line in done.stdout.splitlines():
        what, name, *stamp = line.split()
        if what == "moved":
            say(f"{HUB_GUEST}: {name} restarted on the current runtime")
            wait_hub()
            continue
        # A node that was converted and then switched prints both, the later time last.
        moved[name] = datetime.fromisoformat(*stamp)
        if what == "converted":
            converted = True
            say(f"{name}: {AGENT} is now the shared folder")
        else:
            say(f"{name}: {AGENT_UNIT} restarted on the Hub's agent")
    return moved, converted


def hub_data(path):
    """What the Hub answers there, or nothing."""
    got = guest(HUB_GUEST, "curl", "--fail", "--silent", "--noproxy", "*", "--max-time", "5", API + path, check=False)
    try:
        data = json.loads(got.stdout)["data"]
        return data if isinstance(data, dict) else {}
    except (KeyError, TypeError, ValueError):
        return {}


def bus_usable():
    """Whether the Hub is on the message bus and can use it. It names none while it cannot."""
    bus = hub_data("/realtime").get("bus")
    return isinstance(bus, dict) and bool(bus.get("endpoints") and bus.get("root"))


def hub_ready(bus):
    """The Hub answers with its database up and what the fleet runs on: the message bus, or NATS in a runtime without one."""
    if bus:
        return hub_data("/hub/status").get("database_ok") is True and bus_usable()
    return any(data.get("database_ok") is True and data.get("nats_connected") is True
               for data in map(hub_data, ("/hub/status", "/gateway/status")))


def becomes_ready(bus):
    """Whether the Hub is ready within the bound. A busy one can miss a single read."""
    started = time.monotonic()
    while not hub_ready(bus):
        if time.monotonic() - started >= HUB_WAIT:
            return False
        time.sleep(1)
    return True


def needs(bus):
    return f"database or {'usable message bus' if bus else 'NATS'}"


def wait_hub():
    """Waits until the Hub is ready after one of its units restarted."""
    bus = has_bus()
    if not becomes_ready(bus):
        sys.exit(f"{HUB_GUEST}: the Hub has no {needs(bus)} {HUB_WAIT}s after a restart")


def agents():
    """Every node runs the Hub's agent and is online with it."""
    for name in NODES:
        if node(name) is None:
            sys.exit(f"{name}: unknown to the inner Hub; join the fleet first (fanout-fleet.py join)")
    moved, converted = share_agents()
    for name, stopped in moved.items():
        n = wait_online(name, ONLINE_WAIT, after=stopped)
        if not n or not n.get("online"):
            sys.exit(f"{name}: not online with the new agent after {ONLINE_WAIT}s")
    return converge() if converted else check()


# Every inner guest keeps its journal under 100 MiB. The guests share the inner volume, and an unbounded journal fills it:
# below 512 MiB free NATS JetStream stops and the inner Hub cannot start. The settled record is written last and dropped
# first, so a run that stopped before the restart or the vacuum is finished by the next one. journald reads only *.conf.
# Only the script's own words reach its output: a tool's message could quote more than the failure.
JOURNAL_DIR = "/etc/systemd/journald.conf.d"
JOURNAL_CAP = r"""
f=$1/10-orbit-size.conf; settled=$1/.10-orbit-size.settled
want='[Journal]
SystemMaxUse=100M'
fail() { echo "$1"; exit 1; }
holds() { [ "$(cat "$1" 2>/dev/null)" = "$want" ]; }
if holds "$f" && holds "$settled"; then exit 0; fi
{ rm -f "$settled" && mkdir -p "$1" && printf '%s\n' "$want" >"$f"; } 2>/dev/null || fail "cannot write $f"
systemctl restart systemd-journald >/dev/null 2>&1 || fail "cannot restart systemd-journald (exit $?)"
journalctl --rotate --vacuum-size=100M >/dev/null 2>&1 || fail "cannot vacuum the journal (exit $?)"
{ printf '%s\n' "$want" >"$settled"; } 2>/dev/null || fail "cannot write $settled"
echo "journal capped at 100M"
"""


def in_every_guest(what, step):
    """Runs step(name) in the Hub's guest and every app node, all of them even when one fails, then exits naming each
    guest that failed. step returns the finished command and its own reason for a failure, if it knows one. The raw output
    of incus and the guest's tools stays out of the error: it can quote a guest's configuration."""
    names = [HUB_GUEST, *NODES]
    with ThreadPoolExecutor(max_workers=3) as pool:
        results = list(zip(names, pool.map(step, names)))
    failed = []
    for name, (result, reason) in results:
        if result.returncode == 0:
            continue
        if "Instance is not running" in result.stderr:
            reason = "the guest is not running"
        failed.append(f"{name}: {what} failed: {reason or f'exit {result.returncode}'}")
    if failed:
        sys.exit("; ".join(failed))
    return results


def cap_journals():
    def cap(name):
        result = guest(name, "sh", "-c", JOURNAL_CAP, "journal", JOURNAL_DIR, check=False)
        return result, result.stdout.strip()

    for name, (_, change) in in_every_guest("the journal cap", cap):
        if change:
            say(f"{name}: {change}")


def clean_apt():
    """Empties the package archives in every guest. The package lists stay: the agent reads them to verify security
    updates (crates/agent/src/observer/kernel/security.rs)."""
    def clean(name):
        result = guest(name, "env", "LC_ALL=C", "apt-get", "clean", check=False)
        held = re.search(r"Could not get lock (/var/(?:cache|lib)/apt/[a-z]+/lock)", result.stderr)
        return result, held and f"another process holds the APT lock {held[1]}"

    in_every_guest("apt-get clean", clean)
    say("apt-get clean in every guest")


def converge():
    """The guests' journal cap, before anything needs a healthy Hub; every role on every app node run again with the
    current agent, so no role keeps settings an older agent wrote; then the package archives that left behind."""
    cap_journals()
    status, res = api("POST", "/nodes/converge", {"nodes": list(NODES), "full": True})
    if status != 202:
        sys.exit(f"node:converge answered {status}: {res}")
    say(f"node:converge (full) of {', '.join(NODES)}")
    follow(res["data"]["id"], ROLE_WAIT, "converge")
    clean_apt()
    return check()


def role_states(n):
    return {r["role"]: r["status"] for r in (n or {}).get("roles", [])}


def join(*, share=True):
    healthy = {}
    # The Hub's agent first: node:add and the online wait need its heartbeat, and the Hub's NATS permissions
    # refuse the subjects an older agent publishes on, so an older agent never comes online.
    moved, converted = share_agents() if share else ({}, False)
    for name, spec in NODES.items():
        switched = name in moved
        # Even an online node can be held by an interrupted join or fleet converge.
        if settle(name):
            healthy.clear()
        n = node(name)
        if not switched and n and n.get("online"):
            states = role_states(n)
            if all(states.get(role) == "active" for role in spec["roles"]):
                healthy[name] = n
                continue
        healthy.clear()  # Repairs can outlast earlier nodes' heartbeats.
        if n is None:
            add(name)
        else:
            n = wait_online(name, ONLINE_WAIT)
            if n is None:
                add(name)
            elif not n.get("online"):
                say(f"{name}: offline for {ONLINE_WAIT}s; joining it again")
                remove(name, node_state=n, offline=True)
                add(name)
        n = wait_online(name, ONLINE_WAIT, after=moved.get(name))
        if not n or not n.get("online"):
            sys.exit(f"{name}: not online after the join")
        states = role_states(n)
        for role in spec["roles"]:
            if states.get(role) == "active":
                continue
            status, res = api("POST", f"/nodes/{name}/roles", {"role": role})
            if status != 202:
                sys.exit(f"{name}: node:role:add {role} answered {status}: {res}")
            say(f"{name}: node:role:add {role} (was {states.get(role, 'absent')})")
            follow(res["data"]["id"], ROLE_WAIT, f"{name} role {role}")
    return converge() if converted else check(healthy)


def check(healthy=None):
    failed = False
    # Any remaining online waits must finish before the final binary check.
    states_by_node = {name: (healthy or {}).get(name) or wait_online(name, ONLINE_WAIT) for name in NODES}
    observations = inspect_fleet(NODES)
    gw_version, gw_digest = observations[HUB_GUEST]["agent"]
    for name, spec in NODES.items():
        n = states_by_node[name]
        version, digest = observations[name]["agent"]
        states = role_states(n)
        wanted = {role: states.get(role, "absent") for role in spec["roles"]}
        ok = bool(n and n.get("online")) and all(s == "active" for s in wanted.values())
        failed |= not ok
        agent = version or "none"
        if not gw_version or not version or not digest or digest != gw_digest:
            agent += f" (the Hub has {gw_version})"
            ok = False
            failed = True
        roles = " ".join(f"{role}={state}" for role, state in wanted.items())
        online = "online" if n and n.get("online") else ("offline" if n else "unknown to the Hub")
        print(f"{'ok  ' if ok else 'FAIL'}  {name:<9} {online}, agent {agent}, roles {roles}")
    # The nodes and the binaries can look right beside a Hub that has lost its database or what the fleet runs on.
    bus = bool(observations[HUB_GUEST].get("bus"))
    ready = becomes_ready(bus)
    failed |= not ready
    print(f"ok    {HUB_GUEST:<9} database up, {'message bus usable' if bus else 'on NATS'}" if ready
          else f"FAIL  {HUB_GUEST:<9} no {needs(bus)}")
    code, evidence = attest(observations=observations)
    for line in attest_lines(evidence):
        print(line)
    return 1 if failed or code else 0


if __name__ == "__main__":
    mode = sys.argv[1] if len(sys.argv) > 1 else ""
    if mode not in ("join", "agents", "converge", "journals", "check", "attest"):
        sys.exit("usage: fanout-fleet.py join|agents|converge|journals|check|attest [--json] [node...]")
    if mode == "attest":
        args = sys.argv[2:]
        as_json = "--json" in args
        names = [a for a in args if a != "--json"]
        unknown = [n for n in names if n not in NODES]
        if unknown:
            sys.exit(f"attest: unknown node {' '.join(unknown)} (known: {' '.join(NODES)})")
        code, evidence = attest(names or None)
        if as_json:
            print(json.dumps(evidence, sort_keys=True))
        for line in attest_lines(evidence):
            print(line, file=sys.stderr if as_json else sys.stdout)
        sys.exit(code)
    if mode == "join":
        sys.exit(join(share="--defer-prune" not in sys.argv[2:]))
    if mode == "agents":
        sys.exit(agents())
    if mode == "converge":
        sys.exit(converge())
    if mode == "journals":
        sys.exit(cap_journals())
    if mode == "check":
        sys.exit(check())
