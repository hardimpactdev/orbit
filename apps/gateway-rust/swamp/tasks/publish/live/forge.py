"""Private HTTPS forge for the publication pair, backed by Git's smart HTTP server."""
import base64
import datetime
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import ssl
import subprocess
import sys
import urllib.parse

root = Path(sys.argv[1])
address, gateway_port = sys.argv[2], int(sys.argv[3])
repository = "example/proof"
api_root = "/repos/" + repository
git_root = "/" + repository + ".git"
remote = root / "git" / (repository + ".git")
token_grants = {}
scenario = (root / "scenario").read_text().strip()
waiver = "Docs-unaffected: docs/reference/tasks.md: fixture waiver"
written_body = root / "draft-body"


def branch(name):
    return subprocess.check_output(
        ["git", "--git-dir", str(remote), "rev-parse", "refs/heads/" + name],
        text=True,
    ).strip()


def pull():
    base = branch("main")
    ref = "task-1"
    return {
        "number": 7, "state": "open", "draft": True, "title": "Checked publication",
        "body": written_body.read_text() if written_body.exists() else (
            "Fixture contents.\n\n<!-- orbit:base -->\n## Base\n\n"
            f"- Checked base: `{base}`\n- Default branch head: `{base}`\n"
            "- Behind by: 0 commits\n- Overlapping paths: none\n"
        ),
        "html_url": f"https://github.com/{repository}/pull/7",
        "created_at": "2026-01-02T00:00:00Z",
        "head": {"ref": ref, "sha": branch(ref), "repo": {"full_name": repository}},
        "base": {"ref": "main", "repo": {"full_name": repository}},
    }


def audit(event):
    with (root / "forge-audit.jsonl").open("a") as out:
        out.write(json.dumps(event) + "\n")


class Request(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, code, payload=None, content_type="application/json", headers=()):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode() if payload is not None else b""
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        for key, value in headers:
            self.send_header(key, value)
        self.end_headers()
        if data:
            self.wfile.write(data)

    def body(self, maximum):
        length = int(self.headers.get("Content-Length", "0"))
        if length < 0 or length > maximum:
            raise ValueError("unbounded fixture request")
        return self.rfile.read(length)

    def token(self):
        scheme, _, value = self.headers.get("Authorization", "").partition(" ")
        if scheme.lower() in {"bearer", "token"}:
            return value
        if scheme.lower() == "basic":
            try:
                user, _, password = base64.b64decode(value, validate=True).decode().partition(":")
                if user == "x-access-token":
                    return password
            except ValueError:
                pass
        return ""

    def app_request(self):
        return len(self.token().split(".")) == 3

    def dispatch(self):
        host = self.headers.get("Host", "")
        if host == "gateway.orbit":
            if self.command != "POST" or not self.path.startswith("/api/v1/direct-operations/") or not self.path.endswith("/github-token"):
                return self.send(404)
            connection = http.client.HTTPConnection("10.45.0.1", gateway_port, timeout=15, source_address=("10.45.0.1", 0))
            try:
                connection.request("POST", self.path, self.body(2048), {"Content-Type": "application/json", "Accept": "application/json"})
                result = connection.getresponse()
                return self.send(result.status, result.read())
            finally:
                connection.close()
        if host not in {"github.com", "api.github.com"}:
            return self.send(404)
        url = urllib.parse.urlsplit(self.path)
        path = url.path
        token = self.token()
        grant = token_grants.get(token)
        if path.startswith(git_root + "/"):
            return self.git(url, grant)
        if self.command == "GET" and path == api_root + "/installation" and self.app_request():
            return self.send(200, {"id": 19})
        if self.command == "POST" and path == "/app/installations/19/access_tokens" and self.app_request():
            demand = json.loads(self.body(4096))
            permissions = demand["permissions"]
            if demand["repositories"] != ["proof"] or permissions not in [
                {"contents": "write"}, {"contents": "read", "pull_requests": "read"}, {"pull_requests": "read"},
                {"contents": "write", "pull_requests": "write"},
            ]:
                return self.send(403)
            token = "fixture_" + secrets.token_hex(18)
            token_grants[token] = permissions
            audit({"event": "mint", "permissions": permissions})
            expiry = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(minutes=3)
            return self.send(201, {"token": token, "permissions": permissions, "expires_at": expiry.strftime("%Y-%m-%dT%H:%M:%SZ")})
        if not grant:
            return self.send(401)
        if self.command == "DELETE" and path == "/installation/token":
            del token_grants[token]
            audit({"event": "revoke", "permissions": grant})
            return self.send(204)
        if self.command == "GET" and path == "/installation/repositories":
            return self.send(200, {"total_count": 1, "repositories": [{"full_name": repository}]})
        if self.command == "GET" and path.startswith(api_root + "/git/ref/heads/"):
            name = path.removeprefix(api_root + "/git/ref/heads/")
            if name in {"main", "task-1"} and "contents" in grant:
                return self.send(200, {"ref": "refs/heads/" + name, "object": {"type": "commit", "sha": branch(name)}})
        if "pull_requests" in grant:
            if self.command == "GET" and path == api_root + "/pulls":
                return self.send(200, [pull()])
            if self.command == "GET" and path == api_root + "/pulls/7":
                return self.send(200, pull())
            if self.command == "PATCH" and path == api_root + "/pulls/7" and grant["pull_requests"] == "write":
                current = pull()
                data = json.loads(self.body(65536))
                expected = {field: current[field] for field in ("title", "body")}
                if scenario == "docs-waiver" and not written_body.exists():
                    expected["body"] = expected["body"].replace("Fixture contents.\n\n", f"Fixture contents.\n\n{waiver}\n\n", 1)
                    if data != expected:
                        return self.send(422)
                    written_body.write_text(expected["body"])
                    audit({"event": "waiver_draft_patch"})
                    return self.send(200, pull())
                if data != expected:
                    return self.send(422)
                audit({"event": "same_draft_patch"})
                return self.send(200, current)
        return self.send(404)

    def git(self, url, grant):
        if not grant or "contents" not in grant:
            return self.send(401, headers=(("WWW-Authenticate", 'Basic realm="publication-proof"'),))
        service, method = url.path.removeprefix(git_root), self.command
        push = service == "/git-receive-pack"
        if push or url.query == "service=git-receive-pack":
            if grant["contents"] != "write":
                return self.send(403)
        if not ((method == "GET" and service == "/info/refs") or (method == "POST" and service in {"/git-upload-pack", "/git-receive-pack"})):
            return self.send(404)
        raw = self.body(2 * 1024 * 1024) if method == "POST" else b""
        before = branch("task-1")
        env = {
            "PATH": "/usr/bin:/bin", "GIT_PROJECT_ROOT": str(root / "git"),
            "GIT_HTTP_EXPORT_ALL": "1", "PATH_INFO": url.path, "REQUEST_METHOD": method,
            "QUERY_STRING": url.query, "CONTENT_LENGTH": str(len(raw)),
            "CONTENT_TYPE": self.headers.get("Content-Type", ""), "REMOTE_USER": "fixture",
            "HTTP_GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
        }
        backend = subprocess.run(["git", "http-backend"], input=raw, env=env, capture_output=True, timeout=10)
        head, _, payload = backend.stdout.partition(b"\r\n\r\n")
        headers = dict(line.split(": ", 1) for line in head.decode().split("\r\n") if ": " in line)
        if push:
            audit({"event": "receive_pack", "before": before, "after": branch("task-1")})
        return self.send(int(headers.get("Status", "200").split()[0]), payload, headers.get("Content-Type", "application/octet-stream"))

    do_GET = do_POST = do_DELETE = do_PATCH = dispatch


server = ThreadingHTTPServer((address, 443), Request)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(root.parent / "forge.crt", root.parent / "forge.key")
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
