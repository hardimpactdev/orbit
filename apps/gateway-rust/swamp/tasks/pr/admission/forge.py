#!/usr/bin/env python3
"""Loopback-only GitHub API proxy fixture for Tasks PR-ready and PR-merge parity proofs."""

import argparse
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import secrets
import socket
import ssl
from urllib.parse import urlsplit

REPOSITORY = "nckrtl/launch"
ROOT = "/repos/" + REPOSITORY
HEAD = "b" * 40
READ_PERMS = {"contents", "pull_requests", "checks", "metadata"}


class Forge(ThreadingHTTPServer):
    def __init__(self, port: int):
        super().__init__(("127.0.0.1", port), Request)
        self.tokens: dict[str, dict[str, str]] = {}
        self.tls: ssl.SSLContext | None = None

    def get_request(self):
        connection, address = super().get_request()
        connection.settimeout(5)
        try:
            if self.tls and connection.recv(1, socket.MSG_PEEK) == b"\x16":
                connection = self.tls.wrap_socket(connection, server_side=True)
            return connection, address
        except OSError:
            connection.close()
            raise


class Request(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_json(self, code: int, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def json_body(self):
        try:
            length = int(self.headers.get("Content-Length", 0))
            if 0 < length <= 8192:
                body = json.loads(self.rfile.read(length))
                if isinstance(body, dict):
                    return body
        except ValueError:
            pass
        return {}

    def token(self) -> str:
        scheme, _, value = self.headers.get("Authorization", "").partition(" ")
        if scheme.lower() in {"bearer", "token"}:
            return value
        return ""

    def do_CONNECT(self):
        if self.path != "api.github.com:443" or self.server.tls is None:
            self.send_json(403)
            return
        self.send_response_only(200, "Connection established")
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        with self.server.tls.wrap_socket(self.connection, server_side=True) as tunnel:
            Request(tunnel, self.client_address, self.server)

    def route(self):
        path = urlsplit(self.path).path
        method = self.command
        token = self.token()
        is_jwt = re.fullmatch(r"[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", token) is not None

        if method == "GET" and path == ROOT + "/installation" and is_jwt:
            return 200, {"id": 7}
        if method == "POST" and path == "/app/installations/7/access_tokens" and is_jwt:
            body = self.json_body()
            permissions = body.get("permissions")
            if (
                body.get("repositories") != ["launch"]
                or not isinstance(permissions, dict)
                or not permissions
                or any(k not in READ_PERMS or v != "read" for k, v in permissions.items())
            ):
                return 403, {"message": "Unexpected repository or permissions"}
            issued = secrets.token_urlsafe(24)
            self.server.tokens[issued] = permissions
            expires = datetime.now(timezone.utc) + timedelta(hours=1)
            return 201, {
                "token": issued,
                "expires_at": expires.strftime("%Y-%m-%dT%H:%M:%SZ"),
                "permissions": permissions,
            }

        permissions = self.server.tokens.get(token)
        if permissions is None:
            return 401, {"message": "Unknown credential"}

        if method == "GET" and path == ROOT + "/pulls/43" and permissions.get("pull_requests") == "read":
            return 200, {
                "number": 43,
                "state": "open",
                "draft": True,
                "merged": False,
                "user": {"login": "orbit-bot"},
                "head": {"ref": "feat-43", "sha": HEAD, "repo": {"full_name": REPOSITORY}},
                "base": {"ref": "main", "sha": "a" * 40, "repo": {"full_name": REPOSITORY}},
            }
        if method == "GET" and path == ROOT + "/pulls/44" and permissions.get("pull_requests") == "read":
            return 200, {
                "number": 44,
                "state": "open",
                "draft": False,
                "merged": False,
                "user": {"login": "orbit-bot"},
                "head": {"ref": "feat-44", "sha": HEAD, "repo": {"full_name": REPOSITORY}},
                "base": {"ref": "main", "sha": "a" * 40, "repo": {"full_name": REPOSITORY}},
            }
        if method == "GET" and path == f"{ROOT}/commits/{HEAD}/check-runs" and permissions.get("checks") == "read":
            return 200, {
                "total_count": 1,
                "check_runs": [
                    {
                        "name": "Required checks",
                        "status": "completed",
                        "conclusion": "success",
                        "head_sha": HEAD,
                        "app": {"slug": "github-actions"},
                    }
                ],
            }
        if method == "GET" and path == ROOT + "/pulls/44/reviews" and permissions.get("pull_requests") == "read":
            return 200, [
                {
                    "id": 9001,
                    "state": "APPROVED",
                    "body": "",
                    "commit_id": HEAD,
                    "submitted_at": "2026-06-01T12:00:00Z",
                    "html_url": f"https://github.com/{REPOSITORY}/pull/44#pullrequestreview-9001",
                    "user": {"id": 101, "login": "nckrtl"},
                }
            ]
        return 404, {"message": f"Not found: {method} {path}"}

    def do_GET(self):
        self.send_json(*self.route())

    def do_POST(self):
        self.send_json(*self.route())


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("port_file")
    parser.add_argument("--cert", required=True)
    parser.add_argument("--key", required=True)
    args = parser.parse_args()

    server = Forge(0)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(certfile=args.cert, keyfile=args.key)
    server.tls = context
    Path(args.port_file).write_text(f"{server.server_address[1]}\n")
    server.serve_forever()


if __name__ == "__main__":
    main()
