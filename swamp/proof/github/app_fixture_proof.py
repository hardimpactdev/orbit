#!/usr/bin/env python3
"""Proof of the GitHub App family on a fan-out clone, against recorded GitHub answers.

Runs inside a clone's inner `gateway` container, next to the Gateway, with the standard library only. It serves
recorded GitHub REST answers on 127.0.0.1:18787 and drives the Gateway's HTTP API through register, callback, show,
sync, the signed webhook, destroy and adopt. The Gateway must run with ORBIT_GITHUB_API_URL=http://127.0.0.1:18787
(the clone is disposable; never point a real Gateway at this). No request reaches github.com.

    python3 app_fixture_proof.py --key test_app_key.pem [--api http://127.0.0.1:8080] [--env /etc/orbit/gateway.env]

The key is the throwaway test key committed under crates/gateway/src/github/; it belongs to no GitHub App. The bearer
token is read from the env file and never printed. Exit 0 when every step passes.
"""

import argparse
import base64
import hashlib
import hmac
import json
import sqlite3
import subprocess
import sys
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

APP_ID = 77
WEBHOOK_SECRET = "whsec-fixture-0123456789abcdef"
FIXTURE_PORT = 18787

HITS: dict[str, int] = {}
JWT_ISSUERS: list[str] = []


def app_answer() -> dict:
    return {
        "id": APP_ID,
        "slug": "orbit-fixture",
        "name": "Orbit Fixture",
        "owner": {"login": "acme", "type": "Organization"},
        "html_url": "https://github.com/apps/orbit-fixture",
    }


INSTALLATIONS = [
    {"id": 8, "app_id": APP_ID, "account": {"login": "acme", "type": "Organization"},
     "repository_selection": "selected", "suspended_at": None},
    {"id": 9, "app_id": APP_ID, "account": {"login": "nick", "type": "User"},
     "repository_selection": "all", "suspended_at": None},
]


def fixture_handler(pem: str):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def answer(self, status: int, body) -> None:
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def jwt_issuer(self) -> str | None:
            auth = self.headers.get("Authorization", "")
            if not auth.startswith("Bearer ") or auth.count(".") != 2:
                return None
            claims = auth.split(".")[1]
            claims += "=" * (-len(claims) % 4)
            return str(json.loads(base64.urlsafe_b64decode(claims)).get("iss"))

        def do_GET(self):
            path = self.path.split("?")[0]
            HITS[path] = HITS.get(path, 0) + 1
            if path == "/app":
                JWT_ISSUERS.append(self.jwt_issuer() or "")
                return self.answer(200, app_answer())
            if path == "/app/installations":
                JWT_ISSUERS.append(self.jwt_issuer() or "")
                return self.answer(200, INSTALLATIONS)
            self.answer(404, {"message": "Not Found"})

        def do_POST(self):
            path = self.path.split("?")[0]
            HITS[path] = HITS.get(path, 0) + 1
            if path == "/app-manifests/fixture-code/conversions":
                body = dict(app_answer(), pem=pem, webhook_secret=WEBHOOK_SECRET)
                return self.answer(201, body)
            self.answer(404, {"message": "Not Found"})

    return Handler


class Gateway:
    def __init__(self, base: str, token: str):
        self.base = base.rstrip("/")
        self.token = token

    def call(self, method: str, path: str, body=None, token=True, headers=None, raw: bytes | None = None):
        data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
        req = urllib.request.Request(f"{self.base}/api/v1/{path}", data=data, method=method)
        if token:
            req.add_header("Authorization", f"Bearer {self.token}")
        if data is not None:
            req.add_header("Content-Type", "application/json")
        for k, v in (headers or {}).items():
            req.add_header(k, v)
        try:
            with urllib.request.urlopen(req, timeout=20) as res:
                text = res.read().decode()
                status = res.status
                hdrs = {k.lower(): v for k, v in res.headers.items()}
        except urllib.error.HTTPError as err:
            text = err.read().decode()
            status = err.code
            hdrs = {k.lower(): v for k, v in err.headers.items()}
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            parsed = None
        return status, parsed, text, hdrs


FAILED: list[str] = []


def check(name: str, ok: bool, detail: str = "") -> None:
    print(f"{'PASS' if ok else 'FAIL'} {name}{(' - ' + detail) if detail and not ok else ''}")
    if not ok:
        FAILED.append(name)


def secrets_absent(text: str, pem: str) -> bool:
    return "PRIVATE KEY" not in text and WEBHOOK_SECRET not in text and pem.strip()[40:80] not in text


def sign(body: bytes) -> str:
    return "sha256=" + hmac.new(WEBHOOK_SECRET.encode(), body, hashlib.sha256).hexdigest()


def env_value(path: str, name: str) -> str:
    with open(path) as f:
        for line in f:
            if line.startswith(f"{name}="):
                return line.split("=", 1)[1].strip().strip("'\"")
    raise SystemExit(f"{name} is not in {path}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--key", required=True)
    ap.add_argument("--api", default="http://127.0.0.1:8080")
    ap.add_argument("--env", default="/etc/orbit/gateway.env")
    ap.add_argument("--unit", default="orbit-gateway")
    args = ap.parse_args()
    pem = open(args.key).read()
    gw = Gateway(args.api, env_value(args.env, "ORBIT_TOKEN"))
    db_path = env_value(args.env, "ORBIT_DB")
    api_url = env_value(args.env, "ORBIT_GITHUB_API_URL")
    check("gateway points at the fixture GitHub", api_url == f"http://127.0.0.1:{FIXTURE_PORT}", api_url)

    server = ThreadingHTTPServer(("127.0.0.1", FIXTURE_PORT), fixture_handler(pem))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    since = subprocess.run(["date", "-u", "+%Y-%m-%d %H:%M:%S"], capture_output=True, text=True).stdout.strip()

    # A clean start: no App.
    st, body, _, _ = gw.call("GET", "github/app")
    if st == 200:
        gw.call("DELETE", "github/app")
        st, body, _, _ = gw.call("GET", "github/app")
    check("show without an App is github.app_missing", st == 404 and body["error"]["code"] == "github.app_missing")
    st, _, _, _ = gw.call("GET", "github/app", token=False)
    check("show needs the bearer token", st == 401)

    # github:app:install -> register page -> callback.
    st, body, _, _ = gw.call("POST", "github/app/install", {"name": "Orbit Fixture", "owner": "acme",
                                                            "gateway_url": args.api,
                                                            "webhook_url": "https://hooks.example/api/v1/github/webhook"})
    check("install starts a registration", st == 200 and body["data"]["step"] == "register", str(body))
    state = body["data"]["url"].split("state=", 1)[1]
    st, _, html, hdrs = gw.call("GET", f"github/app/register?state={state}", token=False)
    check("register serves the manifest page without a token", st == 200 and "settings/apps/new" in html
          and hdrs.get("cache-control") == "no-store")
    st, body, _, _ = gw.call("GET", "github/app/register?state=wrong", token=False)
    check("register refuses another state", st == 422 and body["error"]["code"] == "github.registration_invalid")
    st, body, text, _ = gw.call("GET", f"github/app/callback?state={state}&code=fixture-code", token=False)
    check("callback exchanges the code and stores the App", st == 200 and body["data"]["status"] == "registered"
          and body["data"]["app_id"] == APP_ID and body["data"]["webhook_configured"] is True, text)
    check("callback answer holds no key or secret", secrets_absent(text, pem))
    st, _, _, _ = gw.call("GET", f"github/app/callback?state={state}&code=fixture-code", token=False)
    check("a replayed callback is refused", st == 422)
    check("the code was exchanged once", HITS.get("/app-manifests/fixture-code/conversions") == 1, str(HITS))

    # github:app:sync and show.
    st, body, text, _ = gw.call("POST", "github/app/sync")
    check("sync reads the installations", st == 200 and len(body["data"]["installations"]) == 2
          and body["data"]["installations_status"] == "current", text)
    check("sync signs an App JWT for App 77", JWT_ISSUERS and all(i == str(APP_ID) for i in JWT_ISSUERS), str(JWT_ISSUERS))
    st, body, _, _ = gw.call("POST", "github/app/install")
    check("install with an App answers its install page", body["data"]["step"] == "install"
          and body["data"]["accounts"] == ["acme", "nick"])

    # The webhook.
    payload = json.dumps({"action": "created", "installation": {"id": 8, "app_id": APP_ID}}).encode()
    st, body, _, _ = gw.call("POST", "github/webhook", token=False, raw=payload,
                             headers={"X-GitHub-Event": "installation"})
    check("an unsigned delivery is refused", st == 401 and body["error"]["code"] == "github.signature_invalid")
    st, _, _, _ = gw.call("POST", "github/webhook", token=False, raw=payload,
                          headers={"X-GitHub-Event": "installation", "X-Hub-Signature-256": sign(b"{}")})
    check("a delivery signed over another body is refused", st == 401)
    before = HITS.get("/app/installations", 0)
    st, body, _, _ = gw.call("POST", "github/webhook", token=False, raw=payload,
                             headers={"X-GitHub-Event": "installation", "X-Hub-Signature-256": sign(payload)})
    check("a signed installation event syncs", st == 200 and body["data"]["handled"] == "synced"
          and HITS.get("/app/installations", 0) == before + 1, str(body))
    st, body, _, _ = gw.call("POST", "github/webhook", token=False, raw=b"{}",
                             headers={"X-GitHub-Event": "ping", "X-Hub-Signature-256": sign(b"{}")})
    check("ping is answered", st == 200 and body["data"]["handled"] == "pong")

    # Stored encrypted.
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    raw = con.execute("SELECT private_key || coalesce(webhook_secret, '') FROM github_app").fetchone()[0]
    con.close()
    check("the key and webhook secret are stored encrypted", secrets_absent(raw, pem))

    # github:app:destroy, then github:app:adopt of the same App with its key.
    st, body, text, _ = gw.call("DELETE", "github/app")
    check("destroy answers GitHub's delete page", st == 200
          and body["data"]["settings_url"] == "https://github.com/organizations/acme/settings/apps/orbit-fixture", text)
    st, _, _, _ = gw.call("GET", "github/app")
    check("show after destroy is github.app_missing", st == 404)
    st, body, text, _ = gw.call("POST", "github/app/adopt", {"app_id": APP_ID, "private_key": pem,
                                                             "webhook_secret": WEBHOOK_SECRET})
    check("adopt keeps the App's key once GitHub accepts it", st == 200 and body["data"]["slug"] == "orbit-fixture", text)
    check("adopt answer holds no key or secret", secrets_absent(text, pem))
    st, body, _, _ = gw.call("POST", "github/app/adopt", {"app_id": APP_ID, "private_key": pem})
    check("a second adopt is github.app_exists", st == 409 and body["error"]["code"] == "github.app_exists")
    st, body, _, _ = gw.call("POST", "github/app/sync")
    check("sync after adopt", st == 200 and len(body["data"]["installations"]) == 2)

    # Nothing secret in the Gateway's log.
    log = subprocess.run(["journalctl", "-u", args.unit, "--since", since, "--no-pager", "-o", "cat"],
                         capture_output=True, text=True).stdout
    check("the Gateway log holds no key, secret or code", secrets_absent(log, pem) and "fixture-code" not in log)

    gw.call("DELETE", "github/app")
    server.shutdown()
    print(f"{'OK' if not FAILED else 'FAILED'}: {len(FAILED)} failed")
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
