"""Redeem the reservation's Conn pairing and verify the same session later."""

import hashlib
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


def request(path, data=None, token=None):
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    if token is not None:
        headers["Authorization"] = "Bearer " + token
    options = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with options.open(urllib.request.Request(
        "http://127.0.0.1:3773" + path, data=data, headers=headers,
    ), timeout=10) as response:
        body = response.read(65537)
        if len(body) > 65536:
            raise ValueError("unexpected Conn response size")
        return json.loads(body)


def observe(token):
    session = request("/api/auth/session", token=token)
    if session.get("authenticated") is not True or "access:read" not in session.get("scopes", []):
        raise ValueError("Conn session is unavailable")
    descriptor = request("/.well-known/t3/environment")
    identity, label = descriptor["environmentId"], descriptor["label"]
    if not identity or not re.fullmatch(r"[a-z0-9.-]{1,253}", label):
        raise ValueError("unexpected Conn descriptor")
    return {"identity": hashlib.sha256(identity.encode()).hexdigest(), "label": label}


def main():
    action, fixture = sys.argv[1:]
    if not re.fullmatch(r"[a-f0-9]{24}", fixture):
        raise ValueError("fixture identity refused")
    kept = Path("/run/finalize-" + fixture + ".session")
    if action == "pair":
        pairing = json.load(sys.stdin)["data"]["pairing"]["pairing_url"]
        parts = urllib.parse.urlsplit(pairing)
        tokens = urllib.parse.parse_qs(parts.fragment).get("token")
        if not tokens:
            tokens = urllib.parse.parse_qs(parts.query).get("token")
        if not tokens or not tokens[0]:
            raise ValueError("no one-time Conn pairing")
        body = urllib.parse.urlencode({
            "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
            "subject_token": tokens[0],
            "subject_token_type": "urn:t3:params:oauth:token-type:environment-bootstrap",
            "requested_token_type": "urn:ietf:params:oauth:token-type:access_token",
            "client_label": "finalize-fixture",
            "client_device_type": "desktop",
        }).encode()
        token = request("/oauth/token", data=body)["access_token"]
        if not isinstance(token, str) or not token or any(ord(char) < 33 for char in token):
            raise ValueError("no Conn access token")
        with os.fdopen(os.open(kept, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as file:
            file.write(token)
    elif action == "verify":
        token = kept.read_text()
    else:
        raise ValueError("unknown fixture step")
    print(json.dumps(observe(token), separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except urllib.error.HTTPError as error:
        print(f"Conn fixture authentication returned HTTP {error.code}", file=sys.stderr)
        sys.exit(1)
    except (OSError, KeyError, TypeError, ValueError):
        print("Conn fixture could not read or authenticate its session.", file=sys.stderr)
        sys.exit(1)
