"""Orbit's public GitHub read token for `agent`'s Composer in a development container
(docs/reference/development-containers.md#github-read-token).

`agent` runs it from `orbit-github-token.timer`, 5 seconds after boot and every 40 minutes. It asks the container's own GitHub token
route on the Node's forwarder, with the container's GitHub key from the model environment, and sets `github-oauth.github.com` in
`agent`'s global Composer `auth.json`, in the home that `composer config --global home` names. It writes only inside `agent`'s home,
never in a Git checkout, and never through a link that leaves the home.

It never overrides a credential of `agent`'s own. Composer ranks `auth.json` above `config.json`, so before every rotation, and again
right before the write, a GitHub credential in global `config.json` (in the home Composer names) or `COMPOSER_AUTH` stands Orbit down:
it removes only its own entry from `auth.json`, records the stand-down and its reason in its state and writes no token while that
credential is set. A global `auth.json` that is a link stands Orbit down as well, and then it removes nothing. Otherwise Composer
itself reports the credential it would use, and the refresher writes only when there is none or it is one of Orbit's. Its state file holds only the SHA-256
hashes and expiries of the tokens it wrote, so a token whose hash is in it is Orbit's. The state is written before the credential, and
nothing is written when the state cannot be. Right before it writes, it asks Composer again, so an update made during the fetch wins.
Each run first removes Orbit's expired token, even when the fetch then fails. The token never appears in an argument or the output.
"""

import datetime
import hashlib
import json
import os
import pathlib
import subprocess
import sys
import urllib.request

HOME = os.path.expanduser("~")
MODEL_ENVIRONMENT = os.path.join(HOME, ".config", "orbit", "model.env")
STATE = os.path.join(HOME, ".local", "state", "orbit", "github-token.json")
HOST = "github.com"
SETTING = "github-oauth." + HOST
HISTORY = 8
WORKSPACE = "/srv/workspace"


class Refused(Exception):
    pass


def now():
    return datetime.datetime.now(datetime.timezone.utc)


def expiry(value):
    try:
        return datetime.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=datetime.timezone.utc)
    except (TypeError, ValueError):
        return None


def digest(token):
    return hashlib.sha256(token.encode()).hexdigest()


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
    try:
        descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
        with os.fdopen(descriptor, "w") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, path)
    except BaseException:
        if os.path.lexists(temporary):
            os.unlink(temporary)
        raise


def composer(*arguments):
    try:
        return subprocess.run(["composer", "--no-interaction", *arguments], capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired) as exception:
        raise Refused(f"composer failed: {type(exception).__name__}") from exception


def composer_home():
    """The global Composer home that Composer itself names."""
    found = composer("config", "--global", "home")
    folder = found.stdout.strip()
    if found.returncode != 0 or not folder.startswith("/"):
        raise Refused("no global Composer home")
    return folder


def destination(folder):
    """`agent`'s global `auth.json` in `folder`, resolved, or Refused when it is not inside `agent`'s own home."""
    home = os.path.realpath(HOME)
    path = os.path.realpath(os.path.join(folder, "auth.json"))
    inside = lambda root: path.startswith(root.rstrip("/") + "/")  # noqa: E731
    if not inside(home) or inside(os.path.realpath(WORKSPACE)):
        raise Refused("the global Composer home is outside agent's home; nothing is written")
    # No Git checkout holds the file, the home itself and its ancestors included: a Project's files never hold Orbit's token.
    folder = pathlib.PurePosixPath(path).parent
    if any(os.path.lexists(os.path.join(ancestor, ".git")) for ancestor in (folder, *folder.parents)):
        raise Refused("the global Composer home is inside a Git checkout; nothing is written")
    return path


def held_in(value):
    """The `github.com` token of a `github-oauth` section, or None."""
    oauth = value.get("github-oauth") if isinstance(value, dict) else None
    token = oauth.get(HOST) if isinstance(oauth, dict) else None
    return token if isinstance(token, str) and token else None


def user_credential(folder):
    """True when `agent` set a GitHub credential in the global `config.json` of `folder` or in `COMPOSER_AUTH`. Composer ranks
    `COMPOSER_AUTH` above `auth.json`, and `auth.json` above `config.json`, so Orbit's entry in `auth.json` would hide the one in
    `config.json`."""
    config = read_json(os.path.join(folder, "config.json"))
    try:
        environment = json.loads(os.environ.get("COMPOSER_AUTH") or "{}")
    except ValueError:
        environment = None
    return held_in(config.get("config") if isinstance(config, dict) else None) is not None or held_in(environment) is not None


def record(entries, reason=None):
    state = {"tokens": entries[:HISTORY]}
    if reason is not None:
        state["stood_down"] = {"at": now().strftime("%Y-%m-%dT%H:%M:%SZ"), "reason": reason}
    write_private(STATE, json.dumps(state))


def stand_down(folder, entries):
    """Answers True, records why, and writes no token while `agent`'s global `auth.json` in `folder` is a link, or while `agent`
    has a credential of their own in a source above or below `auth.json`. A link is `agent`'s own arrangement, so nothing is removed
    through it; otherwise only Orbit's entry, whose hash is on record, is removed."""
    if os.path.islink(os.path.join(folder, "auth.json")):
        reason = "agent's global auth.json is a link"
    elif user_credential(folder):
        reason = "agent's own GitHub credential is set in config.json or COMPOSER_AUTH"
        path = destination(folder)
        held = held_in(read_json(path)) if os.path.exists(path) else None
        if ours(held, entries) is not None:
            put(path, None, held)
    else:
        return False
    try:
        record(entries, reason)
    except OSError as exception:
        print(f"stand-down not recorded ({type(exception).__name__})", file=sys.stderr)
    print(reason + "; Orbit stood down and wrote no token")
    return True


def in_use():
    """The `github-oauth.github.com` credential Composer would use, from auth.json or config.json, or None."""
    shown = composer("config", "--global", SETTING)
    if shown.returncode == 0:
        return shown.stdout.strip() or None
    if "is not defined" in shown.stderr:
        return None
    raise Refused("composer could not read its GitHub credential")


def put(path, token, expected):
    """Sets, or with None removes, the one entry in auth.json, when it still holds `expected`; every other entry stays."""
    auth = read_json(path) if os.path.exists(path) else {}
    if not isinstance(auth, dict):
        raise Refused("agent's auth.json is not a JSON object; nothing is written")
    oauth = auth.get("github-oauth") if isinstance(auth.get("github-oauth"), dict) else {}
    if oauth.get(HOST) not in (None, expected):
        raise Refused("agent's auth.json holds another GitHub credential; nothing is written")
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


def history():
    state = read_json(STATE)
    entries = state.get("tokens") if isinstance(state, dict) else None
    return [e for e in entries if isinstance(e, dict) and isinstance(e.get("sha256"), str)] if isinstance(entries, list) else []


def ours(token, entries):
    return next((entry for entry in entries if entry["sha256"] == digest(token)), None) if token is not None else None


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
    folder = composer_home()
    entries = history()
    if stand_down(folder, entries):
        return
    path = destination(folder)
    held = in_use()
    mine = ours(held, entries)
    if held is not None and mine is None:
        print("a GitHub credential of agent's own is set; Orbit's token is not written")
        return
    # Orbit's own token past its expiry goes first, whatever the fetch does.
    if mine is not None and (expiry(mine.get("expires_at")) or now()) <= now():
        if in_use() == held:
            put(path, None, held)
        held = None
    issued = fetch()
    if not valid(issued):
        return
    # The state first: a credential is written only when its hash is on record, so the next run knows it as Orbit's.
    kept = [entry for entry in entries if (expiry(entry.get("expires_at")) or now()) > now() - datetime.timedelta(days=1)]
    entries = [{"sha256": digest(issued["token"]), "expires_at": issued["expires_at"]}] + kept
    try:
        record(entries)
    except OSError as exception:
        print(f"state not written ({type(exception).__name__}); nothing is written", file=sys.stderr)
        return
    # Compare and swap: an update made during the fetch wins, and a credential of agent's own set meanwhile stands Orbit down.
    if stand_down(folder, entries):
        return
    if in_use() != held:
        print("agent's GitHub credential changed during the refresh; Orbit's token is not written")
        return
    put(path, issued["token"], held)
    print(f"token written, expires {issued['expires_at']}")


if __name__ == "__main__":
    try:
        refresh()
    except Refused as refusal:
        print(str(refusal), file=sys.stderr)
