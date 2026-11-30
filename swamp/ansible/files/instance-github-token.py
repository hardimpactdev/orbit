"""Orbit's public GitHub read token for Composer in a development container (docs/reference/development-containers.md#github-read-token).

Root runs it from `orbit-github-token.timer`, at boot and about every 40 minutes. `refresh` asks the container's own GitHub token
route on the Node's forwarder with the container's GitHub key from the model environment, then `write`s the token. `write` takes
`{"token", "expires_at"}` on stdin. It sets `github-oauth.github.com` in the global Composer `auth.json` of root, `agent` and
`www-data` (each 0600 and owned by its user) and in a shared `COMPOSER_HOME` that exists, keeps the token and its expiry in a
root-only state file, and passes it to every running container of a nested fleet on this host, which runs the same `write`. A
failed refresh keeps the token until it expires, then removes it, so Composer goes back to anonymous. npm needs none: lockfiles fetch
from the npm registry, not api.github.com. It prints no token.
"""

import datetime
import json
import os
import pwd
import shutil
import subprocess
import sys
import urllib.request

MODEL_ENVIRONMENT = "/home/agent/.config/orbit/model.env"
STATE = "/var/lib/orbit/github-token.json"
USERS = ("root", "agent", "www-data")
SHARED_HOMES = ("/opt/orbit/composer",)
HOST = "github.com"
MAX_DEPTH = 3
# Where a parent puts this program in a nested container.
PUSHED = "/run/orbit-github-token.py"


def now():
    return datetime.datetime.now(datetime.timezone.utc)


def expiry(value):
    try:
        return datetime.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=datetime.timezone.utc)
    except (TypeError, ValueError):
        return None


def valid(issued):
    if not isinstance(issued, dict) or not isinstance(issued.get("token"), str) or not issued["token"]:
        return False
    if not all(c.isalnum() or c in "_.-" for c in issued["token"]):
        return False
    expires = expiry(issued.get("expires_at"))
    return expires is not None and expires > now()


def read_json(path):
    try:
        with open(path) as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return None


def targets():
    """Each global Composer home's auth.json and its owner: Composer picks `~/.config/composer` under XDG, else `~/.composer`."""
    found = []
    for name in USERS:
        try:
            user = pwd.getpwnam(name)
        except KeyError:
            continue
        if not os.path.isdir(user.pw_dir):
            continue
        for folder in (os.path.join(user.pw_dir, ".config", "composer"), os.path.join(user.pw_dir, ".composer")):
            found.append((folder, user.pw_uid, user.pw_gid))
    for folder in SHARED_HOMES:
        if os.path.isdir(folder):
            status = os.stat(folder)
            found.append((folder, status.st_uid, status.st_gid))
    return found


def make_folder(folder, uid, gid):
    missing = []
    while not os.path.isdir(folder):
        missing.append(folder)
        folder = os.path.dirname(folder)
    for path in reversed(missing):
        os.mkdir(path, 0o700)
        os.chown(path, uid, gid)


def put(folder, uid, gid, token, old):
    """Sets or, with token None, removes Orbit's entry; another entry the user wrote stays. A file Composer cannot read stays as it is."""
    path = os.path.join(folder, "auth.json")
    if token is None and not os.path.exists(path):
        return
    auth = read_json(path) if os.path.exists(path) else {}
    if not isinstance(auth, dict):
        return
    oauth = auth.get("github-oauth") if isinstance(auth.get("github-oauth"), dict) else {}
    if token is None:
        if oauth.get(HOST) != old:
            return
        oauth.pop(HOST, None)
    else:
        oauth[HOST] = token
    if oauth:
        auth["github-oauth"] = oauth
    else:
        auth.pop("github-oauth", None)
    if not auth:
        os.unlink(path)
        return
    make_folder(folder, uid, gid)
    temporary = path + ".orbit"
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as handle:
        json.dump(auth, handle, indent=4)
        handle.write("\n")
    os.chown(temporary, uid, gid)
    os.chmod(temporary, 0o600)
    os.replace(temporary, path)


def save(issued):
    os.makedirs(os.path.dirname(STATE), mode=0o755, exist_ok=True)
    descriptor = os.open(STATE + ".tmp", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as handle:
        json.dump({"token": issued["token"], "expires_at": issued["expires_at"]}, handle)
    os.replace(STATE + ".tmp", STATE)


def write(issued, depth):
    for folder, uid, gid in targets():
        put(folder, uid, gid, issued["token"], None)
    save(issued)
    push(issued, depth)


def expire():
    """A token past its expiry goes, and Composer reads GitHub anonymously again."""
    old = read_json(STATE)
    if not isinstance(old, dict):
        return
    if valid(old):
        return
    for folder, uid, gid in targets():
        put(folder, uid, gid, None, old.get("token"))
    os.unlink(STATE)


def push(issued, depth):
    """Every running container on this host's Incus, a nested fleet's Nodes and their Instances, writes the same token."""
    incus = shutil.which("incus")
    if incus is None or depth >= MAX_DEPTH:
        return
    listed = subprocess.run([incus, "list", "--all-projects", "--format", "json"], capture_output=True, text=True, timeout=60)
    if listed.returncode != 0:
        print("incus list failed", file=sys.stderr)
        return
    program = os.path.abspath(__file__)
    for container in json.loads(listed.stdout or "[]"):
        if container.get("status") != "Running" or container.get("type") != "container":
            continue
        project = container.get("project", "default")
        # The program goes to the container's tmpfs, and the token on stdin: neither the token nor a key is an argument.
        result = subprocess.run([incus, "file", "push", "--project", project, "--mode", "0700", program, container["name"] + PUSHED],
                                capture_output=True, text=True, timeout=60)
        if result.returncode == 0:
            result = subprocess.run([incus, "exec", "--project", project, container["name"], "--", "python3", "-I", PUSHED, "write",
                                     str(depth + 1)], input=json.dumps(issued), capture_output=True, text=True, timeout=180)
        print(f"{container['name']}: {'written' if result.returncode == 0 else 'failed'}")
        for line in result.stdout.splitlines():
            if line.endswith((": written", ": failed")):
                print(f"{container['name']}/{line}")


def refresh():
    environment = {}
    try:
        with open(MODEL_ENVIRONMENT) as handle:
            for line in handle:
                name, _, value = line.rstrip("\n").partition("=")
                environment[name] = value
    except OSError:
        pass
    key, api = environment.get("ORBIT_GITHUB_KEY"), environment.get("ORBIT_GITHUB_API")
    issued = None
    if key and api:
        request = urllib.request.Request(api + "/token", headers={"Authorization": "Bearer " + key, "Accept": "application/json"})
        # The forwarder is on the bridge, never through the egress proxy.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(request, timeout=30) as response:
                issued = json.load(response).get("data")
        except Exception as exception:  # noqa: BLE001 - any failure keeps the old token until it expires
            print(f"refresh failed: {type(exception).__name__} {getattr(exception, 'code', '')}", file=sys.stderr)
    else:
        print("no GitHub key in the model environment", file=sys.stderr)
    if valid(issued):
        write(issued, 0)
        print(f"token written, expires {issued['expires_at']}")
        return
    expire()
    old = read_json(STATE)
    if valid(old):
        # Still valid: a nested fleet started since the last write gets it too.
        push(old, 0)


def main(arguments):
    if arguments[:1] == ["write"]:
        issued = json.load(sys.stdin)
        if not valid(issued):
            sys.exit("invalid token")
        write(issued, int(arguments[1]) if len(arguments) > 1 else 0)
        return
    refresh()


if __name__ == "__main__":
    main(sys.argv[1:])
