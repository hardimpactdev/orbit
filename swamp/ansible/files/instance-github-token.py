"""Orbit's public GitHub read token for `agent`'s Composer in a development container
(docs/reference/development-containers.md#github-read-token).

`agent` runs it from `orbit-github-token.timer`, 5 seconds after boot and every 40 minutes. It asks the container's own GitHub token
route on the Node's forwarder, with the container's GitHub key from the model environment, and sets `github-oauth.github.com` in
`agent`'s global Composer `auth.json`, in the home that `composer config --global home` names. It never replaces a credential that
`agent` set: it writes only when the entry is absent or still holds the token Orbit wrote last, which its state file in `agent`'s
state folder records with its expiry. Each run first removes Orbit's expired token, even when the fetch then fails, so Composer goes
back to anonymous. The token never appears in an argument or the output.
"""

import datetime
import json
import os
import subprocess
import sys
import urllib.request

HOME = os.path.expanduser("~")
MODEL_ENVIRONMENT = os.path.join(HOME, ".config", "orbit", "model.env")
STATE = os.path.join(HOME, ".local", "state", "orbit", "github-token.json")
HOST = "github.com"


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


def write_private(path, content):
    os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
    temporary = path + ".orbit"
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as handle:
        handle.write(content)
    os.replace(temporary, path)


def composer_auth():
    """The `auth.json` of `agent`'s global Composer home, as Composer itself resolves it, or None without Composer."""
    try:
        home = subprocess.run(["composer", "config", "--global", "home"], capture_output=True, text=True, timeout=60,
                              env={**os.environ, "COMPOSER_NO_INTERACTION": "1"})
    except (OSError, subprocess.TimeoutExpired):
        return None
    folder = home.stdout.strip()
    return os.path.join(folder, "auth.json") if home.returncode == 0 and folder.startswith("/") else None


def current(path):
    auth = read_json(path) if os.path.exists(path) else {}
    if not isinstance(auth, dict):
        return None, None
    oauth = auth.get("github-oauth")
    return auth, oauth.get(HOST) if isinstance(oauth, dict) else None


def put(path, token):
    """Sets, or with None removes, the one entry; every other entry of the file stays as it is."""
    auth, _ = current(path)
    if auth is None:
        return
    oauth = auth.get("github-oauth") if isinstance(auth.get("github-oauth"), dict) else {}
    if token is None:
        oauth.pop(HOST, None)
    else:
        oauth[HOST] = token
    if oauth:
        auth["github-oauth"] = oauth
    else:
        auth.pop("github-oauth", None)
    if auth:
        write_private(path, json.dumps(auth, indent=4) + "\n")
    elif os.path.exists(path):
        os.unlink(path)


def fetch():
    environment = {}
    try:
        with open(MODEL_ENVIRONMENT) as handle:
            for line in handle:
                name, _, value = line.rstrip("\n").partition("=")
                environment[name] = value
    except OSError:
        pass
    key, api = environment.get("ORBIT_GITHUB_KEY"), environment.get("ORBIT_GITHUB_API")
    if not key or not api:
        print("no GitHub key in the model environment", file=sys.stderr)
        return None
    request = urllib.request.Request(api + "/token", headers={"Authorization": "Bearer " + key, "Accept": "application/json"})
    # The forwarder is on the bridge, never through the egress proxy.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=30) as response:
            return json.load(response).get("data")
    except Exception as exception:  # noqa: BLE001 - any failure leaves only the expiry rule
        print(f"refresh failed: {type(exception).__name__} {getattr(exception, 'code', '')}", file=sys.stderr)
        return None


def refresh():
    path = composer_auth()
    if path is None:
        print("no global Composer home", file=sys.stderr)
        return
    state = read_json(STATE)
    ours = state.get("token") if isinstance(state, dict) else None
    _, held = current(path)
    # Orbit's own token past its expiry goes first, whatever the fetch does.
    if ours is not None and not valid(state):
        if held == ours:
            put(path, None)
            held = None
        os.unlink(STATE)
    issued = fetch()
    if not valid(issued):
        return
    if held is not None and held != ours:
        print("a GitHub credential of agent's own is set; Orbit's token is not written")
        return
    put(path, issued["token"])
    write_private(STATE, json.dumps({"token": issued["token"], "expires_at": issued["expires_at"]}))
    print(f"token written, expires {issued['expires_at']}")


if __name__ == "__main__":
    refresh()
