#!/usr/bin/env python3
"""Proof of the GitHub App family on a fan-out clone, against recorded GitHub answers.

Runs inside a clone's inner `gateway` container, next to the Gateway, with the standard library only. It serves
recorded GitHub REST answers on 127.0.0.1:18787 and drives the Gateway's HTTP API through register, callback, show,
sync, the signed webhook and its Actions observation hint, destroy and adopt. The Gateway must run with ORBIT_GITHUB_API_URL=http://127.0.0.1:18787
(the clone is disposable; never point a real Gateway at this). No request reaches github.com.

    python3 app_fixture_proof.py --key test_app_key.pem [--api http://10.232.2.11:8080] [--env /etc/orbit/gateway.env]
    python3 app_fixture_proof.py --key test_app_key.pem --serve

`--serve` only serves the recorded answers until stopped. The runner's `github_app_fixture` step uses it to adopt the
synthetic App, so a proof case can send signed webhook deliveries.

The key is the throwaway test key committed under crates/gateway-test-support/fixtures/. The Gateway must recognize its own
serving address. Before running, assign an unused local address in the clone's WireGuard CIDR, for example
`ip address add 10.232.2.99/32 dev lo`. Pass `--peer-address` if it differs from 10.232.2.99. The proof first calls
from this address as an unknown peer, then enrolls it without a Gateway grant. Exit 0 when every step passes.
"""

import argparse
import base64
import hashlib
import hmac
import http.client
import json
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

APP_ID = 77
WEBHOOK_SECRET = "whsec-fixture-0123456789abcdef"
FIXTURE_PORT = 18787

HITS: dict[str, int] = {}
JWT_ISSUERS: list[str] = []
# The head SHAs Actions observation read by `head_sha`, in order.
HEAD_READS: list[str] = []

# The observed source: hardimpactdev/orbit through its installation (ci/actions-observe).
SOURCE_REPOSITORY = 1486801149
SOURCE_INSTALLATION = 164772419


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
            path, _, query = self.path.partition("?")
            HITS[path] = HITS.get(path, 0) + 1
            if path == f"/repositories/{SOURCE_REPOSITORY}/actions/runs":
                params = urllib.parse.parse_qs(query)
                HEAD_READS.extend(params.get("head_sha", []))
                return self.answer(200, {"total_count": 0, "workflow_runs": []})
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
            if path == f"/app/installations/{SOURCE_INSTALLATION}/access_tokens":
                expires = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 59 * 60))
                return self.answer(201, {
                    "token": "ghs_fixture_observer", "expires_at": expires,
                    "permissions": {"actions": "read", "metadata": "read"},
                    "repository_selection": "selected",
                    "repositories": [{"id": SOURCE_REPOSITORY, "full_name": "hardimpactdev/orbit"}],
                })
            self.answer(404, {"message": "Not Found"})

    return Handler


class Gateway:
    def __init__(self, base: str, source: str | None = None):
        self.base = urllib.parse.urlsplit(base.rstrip("/"))
        self.source = (source, 0) if source else None

    def call(self, method: str, path: str, body=None, headers=None, raw: bytes | None = None):
        data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
        headers = dict(headers or {})
        if data is not None:
            headers.setdefault("Content-Type", "application/json")
        connection = http.client.HTTPSConnection if self.base.scheme == "https" else http.client.HTTPConnection
        conn = connection(self.base.hostname, self.base.port, timeout=20, source_address=self.source)
        try:
            conn.request(method, f"{self.base.path}/api/v1/{path}", body=data, headers=headers)
            response = conn.getresponse()
            text = response.read().decode()
            status = response.status
            hdrs = {k.lower(): v for k, v in response.getheaders()}
        finally:
            conn.close()
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            parsed = None
        return status, parsed, text, hdrs


def prove_peer_refusals(gw: Gateway, peer: Gateway, address: str) -> None:
    status, body, _, _ = peer.call("GET", "github/app")
    code = (body or {}).get("error", {}).get("code")
    unknown = status == 403 and code == "peer.identity_unknown"
    check("show refuses an unknown peer address", unknown, f"GET github/app returned {status} {code}")
    if not unknown:
        return
    name = "proof-github-app-peer"
    status, body, _, _ = gw.call("POST", "nodes", {"name": name, "agent": False, "wireguard_ip": address})
    code = (body or {}).get("error", {}).get("code")
    check("enroll a peer without a Gateway grant", status == 201, f"POST nodes returned {status} {code}")
    if status != 201:
        return
    try:
        status, body, _, _ = peer.call("GET", "github/app")
        code = (body or {}).get("error", {}).get("code")
        check("show refuses a known peer without a grant", status == 403 and code == "node_access.required",
              f"GET github/app returned {status} {code}")
    finally:
        status, body, _, _ = gw.call("DELETE", f"nodes/{name}", {"offline": True, "force": True})
        check("start removing the proof peer", status == 202)
        if status == 202:
            operation = body["data"]
            deadline = time.monotonic() + 30
            while operation["status"] == "running" and time.monotonic() < deadline:
                time.sleep(operation.get("poll_after_seconds") or 1)
                status, body, _, _ = gw.call("GET", f"operations/{operation['id']}")
                if status != 200:
                    break
                operation = body["data"]
            check("remove the proof peer", operation["status"] == "succeeded")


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


def head_read(sha: str, timeout: float = 15.0) -> bool:
    """Whether Actions observation reads `sha` by head within `timeout`; the hint is served as soon as it arrives."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if sha in HEAD_READS:
            return True
        time.sleep(0.2)
    return sha in HEAD_READS


def prove_actions_hint(peer: Gateway, gw: Gateway) -> None:
    """A handled signed check_run or push hints Actions observation to read its head; the reply stays as before."""
    st, before, _, _ = gw.call("GET", "github/app")
    head = "c" * 40
    check_run = json.dumps({
        "action": "created",
        "repository": {"id": SOURCE_REPOSITORY, "full_name": "orbit-proof/unregistered-repository"},
        "check_run": {"name": "CI", "head_sha": head, "check_suite": {"head_branch": "main"}},
    }).encode()
    unsigned = {"X-GitHub-Event": "check_run", "X-GitHub-Delivery": "proof-hint-unsigned"}
    st, body, _, _ = peer.call("POST", "github/webhook", raw=check_run, headers=unsigned)
    check("an unsigned check_run is refused", st == 401 and body["error"]["code"] == "github.signature_invalid")
    check("an unsigned check_run sends no hint", not head_read(head, timeout=3), str(HEAD_READS))

    headers = {"X-GitHub-Event": "check_run", "X-Hub-Signature-256": sign(check_run),
               "X-GitHub-Delivery": "proof-hint-check-run"}
    st, body, _, _ = peer.call("POST", "github/webhook", raw=check_run, headers=headers)
    check("a signed check_run keeps its reply",
          st == 202 and body["data"] == {"event": "check_run", "handled": "ignored"}, str(body))
    check("a signed check_run hints a read of exactly its head", head_read(head), str(HEAD_READS))
    reads = len(HEAD_READS)
    st, body, _, _ = peer.call("POST", "github/webhook", raw=check_run, headers=headers)
    check("a duplicate check_run is answered as before",
          st == 200 and body["data"] == {"event": "check_run", "handled": "duplicate"}, str(body))
    time.sleep(3)
    check("a duplicate check_run sends no hint", len(HEAD_READS) == reads, str(HEAD_READS))

    pushed = "d" * 40
    push = json.dumps({
        "repository": {"id": SOURCE_REPOSITORY, "full_name": "orbit-proof/unregistered-repository"},
        "ref": "refs/heads/proof", "after": pushed,
    }).encode()
    st, body, _, _ = peer.call("POST", "github/webhook", raw=push, headers={
        "X-GitHub-Event": "push", "X-Hub-Signature-256": sign(push), "X-GitHub-Delivery": "proof-hint-push"})
    check("a signed push keeps its reply", st == 202 and body["data"] == {"event": "push", "handled": "ignored"},
          str(body))
    check("a signed push hints a read of its new head", head_read(pushed), str(HEAD_READS))

    st, after, _, _ = gw.call("GET", "github/app")
    for field in ("webhook_events_ok", "missing_events", "events"):
        check(f"the hint leaves github:app:show {field} unchanged", after["data"][field] == before["data"][field])
    sources = [s for s in after["data"]["actions_observation"] if s["repository_id"] == SOURCE_REPOSITORY]
    check("github:app:show reports the hinted source", len(sources) == 1, str(after["data"]["actions_observation"]))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--key", required=True)
    ap.add_argument("--api", default="http://10.232.2.11:8080")
    ap.add_argument("--peer-address", default="10.232.2.99")
    ap.add_argument("--env", default="/etc/orbit/gateway.env")
    ap.add_argument("--unit", default="orbit-gateway")
    ap.add_argument("--serve", action="store_true", help="only serve the recorded GitHub answers until stopped")
    args = ap.parse_args()
    pem = open(args.key).read()
    if args.serve:
        ThreadingHTTPServer(("127.0.0.1", FIXTURE_PORT), fixture_handler(pem)).serve_forever()
        return 0
    gw = Gateway(args.api)
    peer = Gateway(args.api, source=args.peer_address)
    db_path = env_value(args.env, "ORBIT_DB")
    api_url = env_value(args.env, "ORBIT_GITHUB_API_URL")
    fixture_url = f"http://127.0.0.1:{FIXTURE_PORT}"
    check("gateway points at the fixture GitHub", api_url == fixture_url, api_url)
    if api_url != fixture_url:
        return 1

    server = ThreadingHTTPServer(("127.0.0.1", FIXTURE_PORT), fixture_handler(pem))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    since = subprocess.run(["date", "-u", "+%Y-%m-%d %H:%M:%S"], capture_output=True, text=True).stdout.strip()

    # A clean start: no App.
    st, body, _, _ = gw.call("GET", "github/app")
    if st == 200:
        gw.call("DELETE", "github/app")
        st, body, _, _ = gw.call("GET", "github/app")
    check("show without an App is github.app_missing", st == 404 and body["error"]["code"] == "github.app_missing")
    prove_peer_refusals(gw, peer, args.peer_address)

    # github:app:install -> register page -> callback.
    st, body, _, _ = gw.call("POST", "github/app/install", {"name": "Orbit Fixture", "owner": "acme",
                                                            "gateway_url": args.api,
                                                            "webhook_url": "https://hooks.example/api/v1/github/webhook"})
    check("install starts a registration", st == 200 and body["data"]["step"] == "register", str(body))
    state = body["data"]["url"].split("state=", 1)[1]
    st, _, html, hdrs = peer.call("GET", f"github/app/register?state={state}")
    check("register serves the manifest page for an unknown peer", st == 200 and "settings/apps/new" in html
          and hdrs.get("cache-control") == "no-store")
    st, body, _, _ = gw.call("GET", "github/app/register?state=wrong")
    check("register refuses another state", st == 422 and body["error"]["code"] == "github.registration_invalid")
    st, body, text, _ = peer.call("GET", f"github/app/callback?state={state}&code=fixture-code")
    check("callback exchanges the code and stores the App", st == 200 and body["data"]["status"] == "registered"
          and body["data"]["app_id"] == APP_ID and body["data"]["webhook_configured"] is True, text)
    check("callback answer holds no key or secret", secrets_absent(text, pem))
    st, _, _, _ = peer.call("GET", f"github/app/callback?state={state}&code=fixture-code")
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
    st, body, _, _ = peer.call("POST", "github/webhook", raw=payload,
                             headers={"X-GitHub-Event": "installation"})
    check("an unsigned delivery is refused", st == 401 and body["error"]["code"] == "github.signature_invalid")
    st, _, _, _ = peer.call("POST", "github/webhook", raw=payload,
                          headers={"X-GitHub-Event": "installation", "X-Hub-Signature-256": sign(b"{}")})
    check("a delivery signed over another body is refused", st == 401)
    before = HITS.get("/app/installations", 0)
    st, body, _, _ = peer.call("POST", "github/webhook", raw=payload,
                             headers={"X-GitHub-Event": "installation", "X-Hub-Signature-256": sign(payload)})
    check("a signed installation event syncs", st == 200 and body["data"]["handled"] == "synced"
          and HITS.get("/app/installations", 0) == before + 1, str(body))
    st, body, _, _ = peer.call("POST", "github/webhook", raw=b"{}",
                             headers={"X-GitHub-Event": "ping", "X-Hub-Signature-256": sign(b"{}")})
    check("ping is answered", st == 200 and body["data"]["handled"] == "pong")

    push = json.dumps({
        "repository": {"full_name": "orbit-proof/unregistered-repository"},
        "ref": "refs/heads/main",
        "after": "a" * 40,
    }).encode()
    headers = {"X-GitHub-Event": "push", "X-Hub-Signature-256": sign(push),
               "X-GitHub-Delivery": "proof-unmatched-push"}
    st, body, _, _ = peer.call("POST", "github/webhook", raw=push, headers=headers)
    check("a signed push without a deployment target is ignored",
          st == 202 and body["data"] == {"event": "push", "handled": "ignored"}, str(body))
    st, body, _, _ = peer.call("POST", "github/webhook", raw=push, headers=headers)
    check("an ignored signed push records its delivery GUID",
          st == 200 and body["data"] == {"event": "push", "handled": "duplicate"}, str(body))

    prove_actions_hint(peer, gw)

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
