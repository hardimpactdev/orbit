"""Private GitHub and Packagist observations for one dependency patch."""
import argparse
import base64
from datetime import datetime, timedelta, timezone
from http.server import ThreadingHTTPServer
import json
import os
import re
import secrets
import ssl
import threading
from urllib.parse import parse_qs, urlsplit

from pr_forge import HEAD, MERGE, REPOSITORY, ROOT, TaskForge, TaskRequest

BASE = "a" * 40
READ = {"contents": "read", "pull_requests": "read", "checks": "read", "actions": "read"}
WRITE = {"contents": "write", "pull_requests": "write"}


def package(version):
    reference = "abcd" if version == "1.0.0" else "efab"
    return {
        "name": "acme/library", "version": version, "type": "library",
        "dist": {"type": "zip", "url": f"https://api.github.com/repos/acme/library/zipball/{reference}",
                 "reference": reference, "shasum": ""},
        "source": {"type": "git", "url": "https://github.com/acme/library", "reference": reference},
    }


class DependencyForge(TaskForge):
    def __init__(self):
        ThreadingHTTPServer.__init__(self, ("127.0.0.1", 0), DependencyRequest)
        self.tokens = {}
        self.lock = threading.Lock()
        self.draft = False
        self.merged = os.environ.get("ORBIT_DEPENDENCY_PROOF_ALREADY_MERGED") == "1"
        self.base_tip = MERGE if self.merged else BASE
        self.reviewers = []


class DependencyRequest(TaskRequest):
    def do_CONNECT(self):
        if self.path not in ("api.github.com:443", "repo.packagist.org:443"):
            self.send(403)
            return
        self.send_response_only(200, "Connection established")
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        with self.server.tls.wrap_socket(self.connection, server_side=True) as tunnel:
            DependencyRequest(tunnel, self.client_address, self.server)

    def state(self):
        row = super().state()
        row["head"]["ref"] = "task-1"
        row["changed_files"] = 1
        return row

    def route(self):
        location = urlsplit(self.path)
        path = location.path
        method = self.command
        token = self.token()
        if path == "/proof-state" and method == "GET":
            self.audit("independent_read")
            return 200, self.state()
        if path == "/p2/acme/library.json" and method == "GET":
            self.audit("registry_read")
            return 200, {"packages": {"acme/library": [package("1.0.1"), package("1.0.0")]}}
        if path in {ROOT + "/installation", "/app/installations/7/access_tokens"}:
            if not re.fullmatch(r"[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", token):
                return 403, {"message": "App identity required"}
            if path.endswith("/installation") and method == "GET":
                return 200, {"id": 7}
            if method == "POST":
                body = self.json_body()
                permissions = body.get("permissions")
                if body.get("repositories") != ["launch"] or permissions not in (READ, WRITE):
                    return 403, {"message": "Unexpected scope"}
                issued = secrets.token_urlsafe(24)
                self.server.tokens[issued] = permissions
                self.audit("policy_read_grant" if permissions == READ else "squash_write_grant")
                expiry = (datetime.now(timezone.utc) + timedelta(minutes=55)).strftime("%Y-%m-%dT%H:%M:%SZ")
                return 201, {"token": issued, "expires_at": expiry, "permissions": permissions}
        permissions = self.server.tokens.get(token)
        if permissions is None:
            return 401, {"message": "Unknown credential"}
        if method == "GET" and path == "/installation/repositories":
            self.audit("grant_scope_read")
            return 200, {"total_count": 1, "repositories": [{"full_name": REPOSITORY}]}
        if method == "DELETE" and path == "/installation/token":
            del self.server.tokens[token]
            self.audit("policy_read_revoke" if permissions == READ else "squash_write_revoke")
            return 204, None
        if method == "PUT" and path == ROOT + "/pulls/42/merge" and permissions == WRITE:
            if self.json_body() != {"merge_method": "squash", "sha": HEAD} or self.server.merged:
                return 409, {"message": "Expected one head-guarded squash"}
            self.server.merged = True
            self.server.base_tip = MERGE
            self.audit("head_guarded_squash")
            return 200, {"merged": True, "sha": MERGE}
        if method != "GET":
            return 404, {"message": "Unexpected method"}
        if path == ROOT + "/pulls/42":
            self.audit("policy_pr_read" if permissions == READ else "write_pr_read")
            return 200, self.state()
        if permissions != READ:
            return 403, {"message": "Policy read grant required"}
        if path == ROOT:
            self.audit("repository_read")
            return 200, {"default_branch": "main", "archived": False, "allow_squash_merge": True}
        if path == ROOT + "/pulls/42/files":
            self.audit("files_read")
            return 200, [{"filename": "composer.lock", "status": "modified"}]
        if path == ROOT + "/actions/workflows":
            self.audit("workflow_definitions_read")
            return 200, {"total_count": 2, "workflows": [
                {"id": 1, "path": ".github/workflows/ci.yml", "state": "active"},
                {"id": 2, "path": ".github/workflows/production-smoke.yml", "state": "active"},
            ]}
        if path == ROOT + "/actions/runs":
            self.audit("exact_head_runs_read")
            return 200, {"total_count": 2, "workflow_runs": [
                {"id": i, "workflow_id": i, "check_suite_id": i, "head_sha": HEAD, "head_branch": "task-1",
                 "event": "pull_request", "status": "completed", "conclusion": "success"}
                for i in (1, 2)
            ]}
        if path == ROOT + f"/commits/{HEAD}/check-runs":
            self.audit("exact_head_checks_read")
            return 200, {"total_count": 2, "check_runs": [
                {"id": i, "name": title, "head_sha": HEAD, "app": {"slug": "github-actions"},
                 "check_suite": {"id": i}, "status": "completed", "conclusion": "success"}
                for i, title in ((1, "Required checks"), (2, "smoke"))
            ]}
        if path.startswith(ROOT + "/contents/"):
            name = path.removeprefix(ROOT + "/contents/")
            ref = parse_qs(location.query).get("ref")
            if ref not in ([BASE], [HEAD]):
                return 409, {"message": "Expected one pinned commit"}
            if name == "composer.lock":
                selected = package("1.0.0" if ref == [BASE] else "1.0.1")
                value = {"packages": [selected], "packages-dev": []}
            elif name == "composer.json":
                value = {"require": {"acme/library": "^1.0"}}
            else:
                return 404, {"message": "Unexpected contents"}
            self.audit("exact_contents_read")
            body = json.dumps(value).encode()
            return 200, {"type": "file", "path": name, "encoding": "base64",
                         "size": len(body), "content": base64.b64encode(body).decode()}
        return 404, {"message": "Unexpected policy route"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port_file", type=argparse.FileType("w"))
    parser.add_argument("cert")
    parser.add_argument("key")
    args = parser.parse_args()
    with DependencyForge() as server:
        server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.tls.load_cert_chain(args.cert, args.key)
        print(server.server_port, file=args.port_file, flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
