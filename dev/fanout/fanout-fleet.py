#!/usr/bin/env python3
"""The inner fleet's nodes and roles, through the inner Gateway's API. Runs as root in a base or clone (the container that
holds the inner fleet), where `incus` reaches the inner guests. The bearer token is read from the inner gateway's
gateway.env and never printed.

  fanout-fleet.py join    brings every app node to the joined state: node:add when the Gateway does not know it (or when
                          it stays offline: offline+force node:remove, then node:add again), the Gateway's agent on the
                          node, and each of its roles active (node:role:add for every role that is not). Idempotent: a
                          joined fleet changes nothing.
  fanout-fleet.py agents  puts the Gateway's agent on every joined node (a new version in its agent folder, `current`
                          flipped, the unit restarted) and waits until each is online. omega-clone.sh runtime and refresh
                          run it after a new runtime.
  fanout-fleet.py converge
                          one full node.converge of every app node (POST /nodes/converge with `full`), so every role runs
                          with the current agent's steps and settings. Exits 1 when the Operation fails. omega-base.sh
                          refresh runs it after join.
  fanout-fleet.py check   one line per node: online, agent, roles. Exits 1 when a node is offline or a role is not active.

The nodes, addresses and roles are the inner fleet's (dev/fanout/README.md): app-dev with app-dev, database and websocket;
app-prod with app-prod. Their Instance containers use the node's own proxy (its HTTP_PROXY) as `instance_proxy`.
"""
import hashlib
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request

API = "http://10.232.2.11:8080/api/v1"
GATEWAY = "gateway"
AGENT = "/opt/orbit-agent"
NODES = {
    "app-dev": {"host": "10.232.2.12", "roles": ["app-dev", "database", "websocket"]},
    "app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]},
}
ONLINE_WAIT = 90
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

# The fleet is local: never send these calls through the proxy in the environment.
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
_TOKEN = None


def say(text):
    print(f"[fanout-fleet] {text}", flush=True)


def guest(name, *argv, check=True):
    return subprocess.run(["incus", "exec", name, "--", *argv], capture_output=True, text=True, check=check,
                          stdin=subprocess.DEVNULL)


def token():
    global _TOKEN
    if _TOKEN is None:
        _TOKEN = guest(GATEWAY, "sed", "-n", "s/^ORBIT_TOKEN=//p", "/etc/orbit/gateway.env").stdout.strip()
        if not _TOKEN:
            sys.exit("no ORBIT_TOKEN in the inner gateway's gateway.env")
    return _TOKEN


def _read_json(stream):
    raw = stream.read()
    if not raw:
        return None
    try:
        return json.loads(raw.decode())
    except (UnicodeDecodeError, json.JSONDecodeError):
        return raw.decode(errors="replace")


def api(method, path, body=None):
    headers = {"Authorization": "Bearer " + token()}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(API + path, method=method, data=data, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, _read_json(r)
    except urllib.error.HTTPError as e:
        try:
            return e.code, _read_json(e)
        finally:
            e.close()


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


def follow(op, bound, what):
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
                sys.exit(f"{what}: {data['kind']} {data['status']} after {secs:.0f}s: {detail}")
            say(f"{what}: {data['kind']} succeeded in {secs:.0f}s")
            return data
        remaining = bound - (time.monotonic() - started)
        if remaining <= 0:
            sys.exit(f"{what}: Operation {op} still running after {bound}s")
        poll = data.get("poll_after_seconds")
        delay = POLL_INTERVAL if poll is None else poll
        if delay > 0:
            time.sleep(min(delay, remaining))


def node(name):
    status, body = api("GET", f"/nodes/{name}")
    if status == 404:
        return None
    if status != 200:
        sys.exit(f"GET /nodes/{name}: {status} {body}")
    return body["data"]


def wait_online(name, bound):
    started = time.monotonic()
    while True:
        n = node(name)
        if n and n.get("online"):
            return n
        if time.monotonic() - started >= bound:
            return n
        time.sleep(2)


def has_user(name, user):
    return guest(name, "id", "-u", user, check=False).returncode == 0


def add(name):
    spec = NODES[name]
    fingerprint = guest(name, "ssh-keygen", "-lf", "/etc/ssh/ssh_host_ed25519_key.pub").stdout.split()[1]
    proxy = guest(name, "sh", "-c", "printf %s \"$HTTP_PROXY\"").stdout.strip()
    # A node that was joined before closed root login: the bootstrap logs in as the login user and uses sudo.
    user = "orbit" if has_user(name, "orbit") else "root"
    body = {"name": name, "host": spec["host"], "ssh_host_fingerprint": fingerprint, "ssh_user": user}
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


def sha256(text):
    return hashlib.sha256(text).hexdigest()


def agent_of(name):
    """The version and SHA-256 of `<agent folder>/current/bin/orbit-agent` in a guest, or (None, None)."""
    r = guest(name, "sh", "-c", f"readlink {AGENT}/current && sha256sum {AGENT}/current/bin/orbit-agent", check=False)
    if r.returncode != 0:
        return None, None
    version, digest = r.stdout.split()[:2]
    return version, digest


def agent_current(name):
    """Puts the Gateway's agent on the node: a new version next to the old one, `current` flipped, the unit restarted."""
    version, digest = agent_of(GATEWAY)
    if not version:
        sys.exit(f"the inner gateway has no {AGENT}/current/bin/orbit-agent (omega-runtime-refresh makes it)")
    have, have_digest = agent_of(name)
    if have_digest == digest:
        return False
    binary = subprocess.run(["incus", "file", "pull", f"{GATEWAY}{AGENT}/current/bin/orbit-agent", "-"],
                            capture_output=True, check=True).stdout
    if sha256(binary) != digest:
        sys.exit("the agent changed while it was read")
    subprocess.run(["incus", "file", "push", "--create-dirs", "--uid", "0", "--gid", "0", "--mode", "0755", "-",
                    f"{name}{AGENT}/{version}/bin/orbit-agent"], input=binary, check=True)
    guest(name, "sh", "-c", f"cd {AGENT} && ln -sfn {version} .current.new && mv -T .current.new current && "
                            "systemctl restart orbit-agent.service")
    say(f"{name}: agent {have or 'none'} -> {version}")
    return True


def agents():
    """The Gateway's agent on every node, and every node online with it."""
    for name in NODES:
        if node(name) is None:
            sys.exit(f"{name}: unknown to the inner Gateway; join the fleet first (fanout-fleet.py join)")
        if agent_current(name):
            time.sleep(3)
        n = wait_online(name, ONLINE_WAIT)
        if not n or not n.get("online"):
            sys.exit(f"{name}: not online with the new agent after {ONLINE_WAIT}s")
    return check()


def converge():
    """Every role on every app node run again with the current agent, so no role keeps settings an older agent wrote."""
    status, res = api("POST", "/nodes/converge", {"nodes": list(NODES), "full": True})
    if status != 202:
        sys.exit(f"node:converge answered {status}: {res}")
    say(f"node:converge (full) of {', '.join(NODES)}")
    follow(res["data"]["id"], ROLE_WAIT, "converge")
    return check()


def join():
    for name, spec in NODES.items():
        n = node(name)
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
        if agent_current(name):
            time.sleep(3)
        n = wait_online(name, ONLINE_WAIT)
        if not n or not n.get("online"):
            sys.exit(f"{name}: not online after the join")
        states = {r["role"]: r["status"] for r in n.get("roles", [])}
        for role in spec["roles"]:
            if states.get(role) == "active":
                continue
            status, res = api("POST", f"/nodes/{name}/roles", {"role": role})
            if status != 202:
                sys.exit(f"{name}: node:role:add {role} answered {status}: {res}")
            say(f"{name}: node:role:add {role} (was {states.get(role, 'absent')})")
            follow(res["data"]["id"], ROLE_WAIT, f"{name} role {role}")
    return check()


def check():
    failed = False
    gw_version, gw_digest = agent_of(GATEWAY)
    for name, spec in NODES.items():
        n = wait_online(name, ONLINE_WAIT)
        version, digest = agent_of(name)
        states = {r["role"]: r["status"] for r in (n or {}).get("roles", [])}
        wanted = {role: states.get(role, "absent") for role in spec["roles"]}
        ok = bool(n and n.get("online")) and all(s == "active" for s in wanted.values())
        failed |= not ok
        agent = version or "none"
        if digest != gw_digest:
            agent += f" (the Gateway has {gw_version})"
        roles = " ".join(f"{role}={state}" for role, state in wanted.items())
        online = "online" if n and n.get("online") else ("offline" if n else "unknown to the Gateway")
        print(f"{'ok  ' if ok else 'FAIL'}  {name:<9} {online}, agent {agent}, roles {roles}")
    return 1 if failed else 0


if __name__ == "__main__":
    mode = sys.argv[1] if len(sys.argv) > 1 else ""
    if mode not in ("join", "agents", "converge", "check"):
        sys.exit("usage: fanout-fleet.py join|agents|converge|check")
    token()
    if mode == "join":
        sys.exit(join())
    if mode == "agents":
        sys.exit(agents())
    if mode == "converge":
        sys.exit(converge())
    if mode == "check":
        sys.exit(check())
