#!/usr/bin/env python3
"""Loopback-only GitHub fixture for a single Project proof run."""

import argparse
import base64
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import secrets
import socket
import ssl
import threading
import time
from urllib.parse import urlsplit


REPOSITORY = "nckrtl/launch"
ROOT = "/repos/" + REPOSITORY
HEAD = "b" * 40
MERGE = "c" * 40
WRITE = {"contents": "write", "pull_requests": "write"}
READ = {"contents", "pull_requests", "checks", "metadata"}


class Forge(ThreadingHTTPServer):
    def __init__(self, mode, port):
        super().__init__(("127.0.0.1", port), Request)
        self.mode = mode
        self.tokens = {}
        self.put_received = False
        self.merged = False
        self.lock = threading.Lock()
        self.tls = None

    def get_request(self):
        connection, address = super().get_request()
        connection.settimeout(3)
        try:
            if self.tls and connection.recv(1, socket.MSG_PEEK) == b"\x16":
                connection = self.tls.wrap_socket(connection, server_side=True)
            return connection, address
        except OSError:
            connection.close()
            raise


class Request(BaseHTTPRequestHandler):
    def log_message(self, *_):
        # The proof retains only case results and effect counts.
        pass

    def send(self, code, body=None):
        data = body.encode() if isinstance(body, str) else json.dumps(body).encode() if body is not None else b""
        self.send_response(code)
        self.send_header("Content-Type", "text/plain" if isinstance(body, str) else "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def json_body(self):
        try:
            length = int(self.headers.get("Content-Length", 0))
            if 0 < length <= 4096:
                body = json.loads(self.rfile.read(length))
                if isinstance(body, dict):
                    return body
        except ValueError:
            pass
        return {}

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

    def do_CONNECT(self):
        if self.path != "api.github.com:443" or self.server.tls is None:
            self.send(403)
            return
        self.send_response_only(200, "Connection established")
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        with self.server.tls.wrap_socket(self.connection, server_side=True) as tunnel:
            Request(tunnel, self.client_address, self.server)

    def audit(self, event):
        print(json.dumps({"event": event}), flush=True)

    def route(self):
        path = urlsplit(self.path).path
        method = self.command
        token = self.token()
        app = re.fullmatch(r"[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", token)
        if method == "GET" and path == ROOT + "/installation" and app:
            return 200, {"id": 7}
        if method == "POST" and path == "/app/installations/7/access_tokens" and app:
            body = self.json_body()
            permissions = body.get("permissions")
            if (
                body.get("repositories") != ["launch"] or not isinstance(permissions, dict)
                or not permissions or (
                    permissions != WRITE
                    and any(key not in READ or value != "read" for key, value in permissions.items())
                )
            ):
                return 403, {"message": "Unexpected repository or permissions"}
            issued = secrets.token_urlsafe(24)
            self.server.tokens[issued] = permissions
            expires = datetime.now(timezone.utc) + timedelta(hours=1)
            self.audit("write_issue" if permissions == WRITE else "read_issue")
            return 201, {"token": issued, "expires_at": expires.strftime("%Y-%m-%dT%H:%M:%SZ"), "permissions": permissions}

        permissions = self.server.tokens.get(token)
        if permissions is None:
            return 401, {"message": "Unknown credential"}
        if method == "GET" and path == "/installation/repositories":
            self.audit("scope_read")
            return 200, {"total_count": 1, "repositories": [{"full_name": REPOSITORY}]}
        if method == "DELETE" and path == "/installation/token":
            del self.server.tokens[token]
            self.audit("write_revoke" if permissions == WRITE else "read_revoke")
            return 204, None
        if method == "POST" and path == "/graphql" and permissions.get("pull_requests") == "read":
            variables = self.json_body().get("variables")
            if variables != {"owner": "nckrtl", "repo": "launch", "pr_number": 43}:
                # The CLI versions name the PR-number variable differently.
                if variables != {"owner": "nckrtl", "repo": "launch", "number": 43}:
                    return 403, {"message": "Unexpected pull request query"}
            self.audit("watched_pr_read")
            return 200, {"data": {"repository": {"pullRequest": {
                "number": 43, "url": "https://github.com/" + REPOSITORY + "/pull/43",
                "headRefOid": HEAD, "state": "CLOSED",
            }}}}
        if method == "GET":
            return self.read(path, permissions)
        if method == "PUT" and path == ROOT + "/pulls/42/merge" and permissions == WRITE:
            body = self.json_body()
            if body != {"merge_method": "squash", "sha": HEAD} or self.server.put_received:
                return 409, {"message": "Unexpected head, method or repeat"}
            self.audit("expected_head_put")
            self.server.put_received = True
            self.server.merged = self.server.mode != "timeout-open"
            if self.server.mode != "receipt":
                return None
            return 200, {"merged": True, "sha": MERGE}
        return 404, {"message": "Unexpected route"}

    def read(self, path, permissions):
        if permissions.get("contents") == "read":
            if path == ROOT + "/commits/main" and self.headers.get("Accept") == "application/vnd.github.sha":
                self.audit("head_read")
                return 200, HEAD
            if path == ROOT + "/git/trees/" + HEAD:
                self.audit("tree_read")
                paths = ["composer.json", "composer.lock", "package.json", "bun.lock"]
                tree = [{"path": name, "type": "blob", "sha": "a" * 40} for name in paths]
                return 200, {"sha": HEAD, "truncated": False, "tree": tree}
        if permissions.get("checks") == "read" and path == ROOT + "/commits/" + HEAD + "/check-runs":
            self.audit("checks_read")
            return 200, {"total_count": 1, "check_runs": [{
                "name": "Required checks", "status": "completed", "conclusion": "success",
                "head_sha": HEAD, "app": {"slug": "github-actions"},
            }]}
        if permissions.get("pull_requests") in {"read", "write"} and path in {ROOT + "/pulls/42", ROOT + "/pulls/43"}:
            watched = path.endswith("/43")
            merged = self.server.merged and not watched
            self.audit("watched_pr_read" if watched else "merge_pr_read")
            return 200, {
                "number": 43 if watched else 42, "state": "closed" if merged or watched else "open",
                "merged": merged, "merge_commit_sha": MERGE if merged else None,
                "merged_at": "2026-01-01T00:00:00Z" if merged else None,
                "mergeable": True, "mergeable_state": "clean", "draft": False,
                "head": {"sha": HEAD, "ref": "topic", "repo": {"full_name": REPOSITORY}},
                "base": {"ref": "main", "repo": {"full_name": REPOSITORY}},
            }
        return 404, {"message": "Unexpected read"}

    def dispatch(self):
        with self.server.lock:
            reply = self.route()
        if reply is None:
            # Let the caller's timeout expire while other threads serve cleanup and readback.
            time.sleep(65)
            return
        self.send(*reply)

    do_GET = do_POST = do_DELETE = do_PUT = dispatch


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ready", type=Path)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--cert")
    parser.add_argument("--key")
    parser.add_argument("--mode", choices=["receipt", "timeout-merged", "timeout-open"], default="receipt")
    args = parser.parse_args()
    if bool(args.cert) != bool(args.key):
        parser.error("--cert and --key must be supplied together")
    with Forge(args.mode, args.port) as server:
        if args.cert:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(args.cert, args.key)
            server.tls = context
        ready = args.ready.with_suffix(".tmp")
        ready.write_text(str(server.server_port), encoding="ascii")
        ready.replace(args.ready)
        server.serve_forever()


if __name__ == "__main__":
    main()
