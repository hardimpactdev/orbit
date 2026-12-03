"""Loopback TLS forge for the authorized automatic-ready and guarded-squash proof."""
import argparse
from datetime import datetime, timedelta, timezone
from http.server import ThreadingHTTPServer
import re
import secrets
import ssl
import threading
from urllib.parse import urlsplit

from forge_fixture import Forge, Request, REPOSITORY, ROOT, HEAD, MERGE


class TaskForge(Forge):
    def __init__(self):
        ThreadingHTTPServer.__init__(self, ("127.0.0.1", 0), TaskRequest)
        self.tokens = {}
        self.lock = threading.Lock()
        self.draft = True
        self.merged = False
        self.base_tip = "a" * 40
        self.reviewers = [{"login": "fixture-reviewer"}]


class TaskRequest(Request):
    def do_CONNECT(self):
        if self.path != "api.github.com:443":
            self.send(403)
            return
        self.send_response_only(200, "Connection established")
        self.end_headers()
        self.wfile.flush()
        self.close_connection = True
        with self.server.tls.wrap_socket(self.connection, server_side=True) as tunnel:
            TaskRequest(tunnel, self.client_address, self.server)

    def state(self):
        return {
            "number": 42, "node_id": "PR_proof_42", "state": "closed" if self.server.merged else "open",
            "draft": self.server.draft, "merged": self.server.merged, "mergeable": True, "mergeable_state": "clean",
            "merge_commit_sha": MERGE if self.server.merged else None,
            "merged_at": "2026-01-01T00:00:00Z" if self.server.merged else None,
            "requested_reviewers": self.server.reviewers, "user": {"login": "fixture-author"},
            "head": {"sha": HEAD, "ref": "topic", "repo": {"full_name": REPOSITORY, "id": 13}},
            "base": {"sha": self.server.base_tip, "ref": "main", "repo": {"full_name": REPOSITORY, "id": 13}},
        }

    def route(self):
        path = urlsplit(self.path).path
        if path == "/proof-state" and self.command == "GET":
            self.audit("independent_read")
            return 200, self.state()
        token = self.token()
        if path in {ROOT + "/installation", "/app/installations/7/access_tokens"}:
            if not re.fullmatch(r"[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", token):
                return 403, {"message": "App identity required"}
            if path.endswith("/installation") and self.command == "GET":
                return 200, {"id": 7}
            if self.command == "POST":
                body = self.json_body()
                permissions = body.get("permissions")
                if body.get("repositories") != ["launch"] or permissions not in [
                    {"pull_requests": "read"}, {"checks": "read"}, {"pull_requests": "write"},
                    {"contents": "write", "pull_requests": "write"},
                ]:
                    return 403, {"message": "Unexpected scope"}
                issued = secrets.token_urlsafe(24)
                self.server.tokens[issued] = permissions
                scopes = {("write", False): "ready_grant", ("write", True): "merge_grant"}
                self.audit(scopes.get((permissions.get("pull_requests"), "contents" in permissions), "read_grant"))
                expiry = (datetime.now(timezone.utc) + timedelta(minutes=55)).strftime("%Y-%m-%dT%H:%M:%SZ")
                return 201, {"token": issued, "expires_at": expiry, "permissions": permissions}
        permissions = self.server.tokens.get(token)
        if permissions is None:
            return 401, {"message": "Unknown credential"}
        if self.command == "GET" and path == "/installation/repositories":
            self.audit("grant_scope_read")
            return 200, {"total_count": 1, "repositories": [{"full_name": REPOSITORY}]}
        if self.command == "DELETE" and path == "/installation/token":
            del self.server.tokens[token]
            scopes = {("write", False): "ready_revoke", ("write", True): "merge_revoke"}
            self.audit(scopes.get((permissions.get("pull_requests"), "contents" in permissions), "read_revoke"))
            return 204, None
        if self.command == "GET" and path == ROOT + "/pulls/42":
            self.audit("write_pr_read" if permissions.get("pull_requests") == "write" else "admission_pr_read")
            return 200, self.state()
        if self.command == "GET" and path == ROOT + "/pulls/42/reviews" and permissions.get("pull_requests") == "read":
            self.audit("approval_read")
            return 200, [{"id": 57, "user": {"login": "nckrtl", "id": 17}, "state": "APPROVED",
                          "commit_id": HEAD, "submitted_at": "2026-01-01T00:00:00Z",
                          "html_url": f"https://github.com/{REPOSITORY}/pull/42#pullrequestreview-57", "body": ""}]
        if self.command == "POST" and path == "/graphql" and permissions == {"pull_requests": "write"}:
            body = self.json_body()
            if "markPullRequestReadyForReview" not in body.get("query", "") or not self.server.draft:
                return 409, {"message": "Expected one ready mutation"}
            if body.get("variables", {}).get("id") != "PR_proof_42" and 'pullRequestId: "PR_proof_42"' not in body.get("query", ""):
                return 409, {"message": "Wrong PR"}
            self.server.draft = False
            self.audit("ready_mutation")
            return 200, {"data": {"markPullRequestReadyForReview": {"pullRequest": {"isDraft": False}}}}
        if self.command == "PUT" and path == ROOT + "/pulls/42/merge" and permissions == {"pull_requests": "write", "contents": "write"}:
            if self.json_body() != {"merge_method": "squash", "sha": HEAD} or self.server.draft or self.server.merged:
                return 409, {"message": "Expected one head-guarded squash"}
            self.server.merged = True
            self.server.base_tip = MERGE
            self.audit("head_guarded_squash")
            return 200, {"merged": True, "sha": MERGE}
        if self.command == "GET":
            return self.read(path, permissions)
        return 404, {"message": "Unexpected route"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port_file", type=argparse.FileType("w"))
    parser.add_argument("cert")
    parser.add_argument("key")
    args = parser.parse_args()
    with TaskForge() as server:
        server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.tls.load_cert_chain(args.cert, args.key)
        print(server.server_port, file=args.port_file, flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
