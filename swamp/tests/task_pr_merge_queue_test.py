from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import threading
import unittest
from typing import Any

import yaml

REPO_ROOT = Path(__file__).resolve().parents[2]
WORKFLOW_PATH = REPO_ROOT / "swamp" / "workflows" / "workflow-operation-task-pr-merge.yaml"

STEP_NAME = "Enqueue or squash on expected head"
HEAD_SHA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
OTHER_SHA = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
MERGE_SHA = "cccccccccccccccccccccccccccccccccccccccc"
SYNTHETIC_GROUP_SHA = "dddddddddddddddddddddddddddddddddddddddd"


def _load_workflow() -> dict[str, Any]:
    with WORKFLOW_PATH.open("r", encoding="utf-8") as fh:
        data = yaml.safe_load(fh)
    assert isinstance(data, dict)
    return data


def _merge_step(workflow: dict[str, Any]) -> dict[str, Any]:
    for job in workflow["jobs"]:
        if job["name"] == "merge":
            for step in job["steps"]:
                if step["name"] == STEP_NAME:
                    return step
    raise AssertionError(f"{STEP_NAME!r} step not found")


def _eval_cel_env_value(raw: Any, intent: dict[str, Any], run_id: str) -> str:
    """Evaluate the workflow YAML's actual env expression against caller inputs."""
    if not isinstance(raw, str):
        return str(raw)
    m = re.fullmatch(r"\$\{\{\s*(.+?)\s*\}\}", raw)
    if not m:
        return raw
    expr = m.group(1)

    if expr.startswith("vault.get("):
        return "ghs_test_write_token"

    # Ternary: "<key>" in inputs.intent && inputs.intent.<key> != null ? inputs.intent.<key> : "<default>"
    ternary = re.fullmatch(
        r'"([A-Za-z0-9_]+)"\s+in\s+inputs\.intent\s*&&\s*inputs\.intent\.([A-Za-z0-9_]+)\s*!=\s*null\s*\?\s*inputs\.intent\.([A-Za-z0-9_]+)\s*:\s*"([^"]*)"',
        expr,
    )
    if ternary:
        k1, k2, k3, default = ternary.groups()
        assert k1 == k2 == k3, f"inconsistent ternary keys in {expr!r}"
        val = intent.get(k1)
        return str(val) if (k1 in intent and val is not None) else default

    # Simple concatenation of string literals, run.id, inputs.intent.<key>, string(inputs.intent.<key>)
    parts = [p.strip() for p in expr.split("+")]
    out: list[str] = []
    for part in parts:
        if len(part) >= 2 and part[0] == '"' and part[-1] == '"':
            out.append(part[1:-1])
        elif part == "run.id":
            out.append(run_id)
        elif part.startswith("inputs.intent."):
            key = part[len("inputs.intent.") :]
            out.append(str(intent[key]))
        elif part.startswith("string(inputs.intent.") and part.endswith(")"):
            key = part[len("string(inputs.intent.") : -1]
            out.append(str(intent[key]))
        else:
            raise AssertionError(f"unsupported CEL env expression in test: {expr!r}")
    return "".join(out)


def _assert_enqueue_mutation_binds_head_guard(query: str) -> None:
    """Verify the GraphQL mutation text declares and passes pullRequestId and expectedHeadOid."""
    normalized = " ".join(query.split())
    assert re.search(r"\$pullRequestId\s*:\s*ID!", normalized), f"missing $pullRequestId declaration: {normalized}"
    assert re.search(r"\$expectedHeadOid\s*:\s*GitObjectID!", normalized), (
        f"missing $expectedHeadOid declaration: {normalized}"
    )
    input_match = re.search(r"enqueuePullRequest\s*\(\s*input\s*:\s*\{([^}]*)\}\s*\)", normalized)
    assert input_match is not None, f"missing enqueuePullRequest(input: {{...}}): {normalized}"
    input_fields = input_match.group(1)
    assert re.search(r"\bpullRequestId\s*:\s*\$pullRequestId\b", input_fields), (
        f"pullRequestId not bound in input: {input_fields}"
    )
    assert re.search(r"\bexpectedHeadOid\s*:\s*\$expectedHeadOid\b", input_fields), (
        f"expectedHeadOid not bound in input: {input_fields}"
    )


def _write_gh_shim(bin_dir: Path, base_url: str) -> None:
    gh_path = bin_dir / "gh"
    gh_path.write_text(
        f"""#!/usr/bin/env python3
import json
import os
import sys
import urllib.error
import urllib.request

args = sys.argv[1:]
if not args or args[0] != "api":
    sys.stderr.write(f"unexpected gh subcommand: {{args!r}}\\n")
    sys.exit(2)

i = 1
method = None
fields = {{}}
endpoint = None
while i < len(args):
    arg = args[i]
    if arg in ("--method", "-X"):
        method = args[i + 1]
        i += 2
    elif arg in ("-f", "--raw-field"):
        raw = args[i + 1]
        key, val = raw.split("=", 1)
        fields[key] = val
        i += 2
    elif arg.startswith("-"):
        sys.stderr.write(f"unsupported gh api flag: {{arg}}\\n")
        sys.exit(2)
    else:
        endpoint = arg
        i += 1

if endpoint is None:
    sys.stderr.write("missing gh api endpoint\\n")
    sys.exit(2)

if endpoint == "graphql":
    method = method or "POST"
    path = "/graphql"
    query = fields.pop("query", "")
    payload = {{"query": query, "variables": fields}}
    body = json.dumps(payload).encode("utf-8")
else:
    method = method or ("POST" if fields else "GET")
    path = "/" + endpoint.lstrip("/")
    body = json.dumps(fields).encode("utf-8") if fields else None

headers = {{
    "Authorization": f"Bearer {{os.environ.get('GH_TOKEN', '')}}",
    "Accept": "application/vnd.github+json",
}}
if body is not None:
    headers["Content-Type"] = "application/json"

req = urllib.request.Request(f"{base_url}{{path}}", data=body, headers=headers, method=method)
try:
    with urllib.request.urlopen(req, timeout=10) as resp:
        sys.stdout.write(resp.read().decode("utf-8"))
except urllib.error.HTTPError as exc:
    sys.stderr.write(exc.read().decode("utf-8"))
    sys.exit(1)
""",
        encoding="utf-8",
    )
    gh_path.chmod(gh_path.stat().st_mode | stat.S_IXUSR)


class _StubGitHub:
    def __init__(self, handler_fn):
        self.requests: list[dict[str, Any]] = []
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def _handle(self, method: str) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw_body = self.rfile.read(length).decode("utf-8") if length > 0 else ""
                parsed = json.loads(raw_body) if raw_body else None
                record = {
                    "method": method,
                    "path": self.path,
                    "authorization": self.headers.get("Authorization"),
                    "body": parsed,
                }
                stub.requests.append(record)
                status, response_body = handler_fn(record)
                encoded = (
                    response_body.encode("utf-8")
                    if isinstance(response_body, str)
                    else json.dumps(response_body).encode("utf-8")
                )
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

            def do_GET(self) -> None:  # noqa: N802
                self._handle("GET")

            def do_POST(self) -> None:  # noqa: N802
                self._handle("POST")

            def do_PUT(self) -> None:  # noqa: N802
                self._handle("PUT")

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                pass

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def base_url(self) -> str:
        host, port = self._server.server_address
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


def _valid_pr_lookup(number: int = 42, node_id: str = "PR_kwDO123", head_sha: str = HEAD_SHA) -> dict[str, Any]:
    return {"node_id": node_id, "number": number, "head": {"sha": head_sha}}


class TaskPrMergeQueueWorkflowTest(unittest.TestCase):
    def _run_merge_step(
        self,
        *,
        intent: dict[str, Any],
        handler_fn,
        override_merge_mode: str | None = None,
    ) -> tuple[subprocess.CompletedProcess[str], list[dict[str, Any]]]:
        workflow = _load_workflow()
        step = _merge_step(workflow)
        script = step["task"]["inputs"]["run"]
        step_env = step["task"]["inputs"]["env"]

        stub = _StubGitHub(handler_fn)
        try:
            with tempfile.TemporaryDirectory() as tmpdir:
                bin_dir = Path(tmpdir) / "bin"
                bin_dir.mkdir()
                _write_gh_shim(bin_dir, stub.base_url)

                resolved_env = {
                    k: _eval_cel_env_value(v, intent, "test-run-id")
                    for k, v in step_env.items()
                }
                resolved_env["GH_CONFIG_DIR"] = str(Path(tmpdir) / "gh-config")
                if override_merge_mode is not None:
                    resolved_env["ORBIT_MERGE_MODE"] = override_merge_mode

                env = os.environ.copy()
                env.update(resolved_env)
                env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"

                result = subprocess.run(
                    ["bash", "-c", script],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                return result, stub.requests
        finally:
            stub.close()

    def test_enqueue_intent_sends_graphql_mutation_and_emits_pending_receipt(self) -> None:
        def handler(req: dict[str, Any]) -> tuple[int, Any]:
            if req["method"] == "GET" and req["path"] == "/repos/example/trial/pulls/42":
                return 200, _valid_pr_lookup()
            if req["method"] == "POST" and req["path"] == "/graphql":
                return 200, {
                    "data": {
                        "enqueuePullRequest": {
                            "mergeQueueEntry": {
                                "id": "MQE_kwDO999",
                                "state": "QUEUED",
                                "headCommit": {"oid": HEAD_SHA},
                                "pullRequest": {"id": "PR_kwDO123", "number": 42, "headRefOid": HEAD_SHA},
                            }
                        }
                    }
                }
            raise AssertionError(f"unexpected request: {req}")

        result, requests = self._run_merge_step(
            intent={
                "node_id": 209,
                "project_id": 5,
                "group_id": 12,
                "repository": "example/trial",
                "pr_number": 42,
                "head_sha": HEAD_SHA,
                "merge_mode": "enqueue",
                "base_ref": "main",
            },
            handler_fn=handler,
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([r["method"] for r in requests], ["GET", "POST"])
        self.assertEqual(requests[0]["path"], "/repos/example/trial/pulls/42")
        self.assertEqual(requests[1]["path"], "/graphql")
        _assert_enqueue_mutation_binds_head_guard(requests[1]["body"]["query"])
        self.assertEqual(
            requests[1]["body"]["variables"],
            {"pullRequestId": "PR_kwDO123", "expectedHeadOid": HEAD_SHA},
        )
        self.assertFalse(any(r["method"] == "PUT" for r in requests))

        receipt = json.loads(result.stdout)
        self.assertEqual(
            receipt,
            {
                "queued": True,
                "merged": False,
                "status": "pending",
                "repository": "example/trial",
                "pull_request_number": 42,
                "pull_request_id": "PR_kwDO123",
                "head_sha": HEAD_SHA,
                "queue_entry_id": "MQE_kwDO999",
                "queue_state": "QUEUED",
            },
        )

    def test_enqueue_accepts_awaiting_checks_with_synthetic_merge_group_head_commit(self) -> None:
        for head_commit_value in ({"oid": SYNTHETIC_GROUP_SHA}, None):
            def handler(req: dict[str, Any], hc=head_commit_value) -> tuple[int, Any]:
                if req["method"] == "GET" and req["path"] == "/repos/example/trial/pulls/42":
                    return 200, _valid_pr_lookup()
                if req["method"] == "POST" and req["path"] == "/graphql":
                    return 200, {
                        "data": {
                            "enqueuePullRequest": {
                                "mergeQueueEntry": {
                                    "id": "MQE_kwDO888",
                                    "state": "AWAITING_CHECKS",
                                    "headCommit": hc,
                                    "pullRequest": {"id": "PR_kwDO123", "number": 42, "headRefOid": HEAD_SHA},
                                }
                            }
                        }
                    }
                raise AssertionError(f"unexpected request: {req}")

            result, requests = self._run_merge_step(
                intent={
                    "node_id": 209,
                    "project_id": 5,
                    "group_id": 12,
                    "repository": "example/trial",
                    "pr_number": 42,
                    "head_sha": HEAD_SHA,
                    "merge_mode": "enqueue",
                    "base_ref": "main",
                },
                handler_fn=handler,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual([r["method"] for r in requests], ["GET", "POST"])
            receipt = json.loads(result.stdout)
            self.assertEqual(receipt["queued"], True)
            self.assertEqual(receipt["merged"], False)
            self.assertEqual(receipt["status"], "pending")
            self.assertEqual(receipt["head_sha"], HEAD_SHA)
            self.assertEqual(receipt["queue_entry_id"], "MQE_kwDO888")
            self.assertEqual(receipt["queue_state"], "AWAITING_CHECKS")

    def test_enqueue_lookup_wrong_pr_number_or_head_fails_with_zero_graphql_posts(self) -> None:
        bad_lookups: list[tuple[str, Any]] = [
            ("wrong_pr_number", {"node_id": "PR_kwDO999", "number": 43, "head": {"sha": HEAD_SHA}}),
            ("fractional_pr_number", {"node_id": "PR_kwDO123", "number": 42.0, "head": {"sha": HEAD_SHA}}),
            ("wrong_head_sha", {"node_id": "PR_kwDO123", "number": 42, "head": {"sha": OTHER_SHA}}),
            ("malformed_json", "{not-json"),
        ]
        for label, payload in bad_lookups:
            with self.subTest(case=label):
                def handler(req: dict[str, Any], body=payload) -> tuple[int, Any]:
                    if req["method"] == "GET" and req["path"] == "/repos/example/trial/pulls/42":
                        return 200, body
                    raise AssertionError(f"unexpected write request after invalid lookup ({label}): {req}")

                result, requests = self._run_merge_step(
                    intent={
                        "node_id": 209,
                        "project_id": 5,
                        "group_id": 12,
                        "repository": "example/trial",
                        "pr_number": 42,
                        "head_sha": HEAD_SHA,
                        "merge_mode": "enqueue",
                        "base_ref": "main",
                    },
                    handler_fn=handler,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout.strip(), "")
                self.assertEqual([r["method"] for r in requests], ["GET"])

    def test_enqueue_moved_head_graphql_error_fails_without_direct_fallback(self) -> None:
        def handler(req: dict[str, Any]) -> tuple[int, Any]:
            if req["method"] == "GET" and req["path"] == "/repos/example/trial/pulls/42":
                return 200, _valid_pr_lookup()
            if req["method"] == "POST" and req["path"] == "/graphql":
                return 200, {
                    "data": {"enqueuePullRequest": None},
                    "errors": [{"message": "Expected head OID does not match current head"}],
                }
            raise AssertionError(f"unexpected request: {req}")

        result, requests = self._run_merge_step(
            intent={
                "node_id": 209,
                "project_id": 5,
                "group_id": 12,
                "repository": "example/trial",
                "pr_number": 42,
                "head_sha": HEAD_SHA,
                "merge_mode": "enqueue",
                "base_ref": "main",
            },
            handler_fn=handler,
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout.strip(), "")
        self.assertIn("Expected head OID does not match current head", result.stderr)
        self.assertFalse(any(r["method"] == "PUT" for r in requests))

    def test_enqueue_http_error_and_malformed_mutation_responses_fail_without_direct_fallback(self) -> None:
        def http_error_handler(req: dict[str, Any]) -> tuple[int, Any]:
            if req["method"] == "GET":
                return 200, _valid_pr_lookup()
            if req["method"] == "POST" and req["path"] == "/graphql":
                return 422, {"message": "Pull request cannot be enqueued"}
            raise AssertionError(f"unexpected request: {req}")

        res_http, reqs_http = self._run_merge_step(
            intent={
                "node_id": 209,
                "project_id": 5,
                "group_id": 12,
                "repository": "example/trial",
                "pr_number": 42,
                "head_sha": HEAD_SHA,
                "merge_mode": "enqueue",
                "base_ref": "main",
            },
            handler_fn=http_error_handler,
        )
        self.assertNotEqual(res_http.returncode, 0)
        self.assertFalse(any(r["method"] == "PUT" for r in reqs_http))

        malformed_responses: list[tuple[str, Any]] = [
            ("missing_entry", {"data": {"enqueuePullRequest": {"mergeQueueEntry": None}}}),
            (
                "missing_pull_request",
                {"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "MQE_1", "state": "QUEUED"}}}},
            ),
            (
                "contradictory_pr_node_id",
                {
                    "data": {
                        "enqueuePullRequest": {
                            "mergeQueueEntry": {
                                "id": "MQE_1",
                                "state": "QUEUED",
                                "pullRequest": {"id": "PR_OTHER", "number": 42, "headRefOid": HEAD_SHA},
                            }
                        }
                    }
                },
            ),
            (
                "fractional_pr_number",
                {
                    "data": {
                        "enqueuePullRequest": {
                            "mergeQueueEntry": {
                                "id": "MQE_1",
                                "state": "QUEUED",
                                "pullRequest": {"id": "PR_kwDO123", "number": 42.0, "headRefOid": HEAD_SHA},
                            }
                        }
                    }
                },
            ),
            (
                "invalid_queue_state",
                {
                    "data": {
                        "enqueuePullRequest": {
                            "mergeQueueEntry": {
                                "id": "MQE_1",
                                "state": "UNKNOWN_STATE",
                                "pullRequest": {"id": "PR_kwDO123", "number": 42, "headRefOid": HEAD_SHA},
                            }
                        }
                    }
                },
            ),
            (
                "malformed_errors_object",
                {
                    "errors": {"message": "non-list error"},
                    "data": {
                        "enqueuePullRequest": {
                            "mergeQueueEntry": {
                                "id": "MQE_1",
                                "state": "QUEUED",
                                "pullRequest": {"id": "PR_kwDO123", "number": 42, "headRefOid": HEAD_SHA},
                            }
                        }
                    },
                },
            ),
        ]
        for label, payload in malformed_responses:
            with self.subTest(case=label):
                def handler(req: dict[str, Any], body=payload) -> tuple[int, Any]:
                    if req["method"] == "GET":
                        return 200, _valid_pr_lookup()
                    if req["method"] == "POST" and req["path"] == "/graphql":
                        return 200, body
                    raise AssertionError(f"unexpected request ({label}): {req}")

                res, reqs = self._run_merge_step(
                    intent={
                        "node_id": 209,
                        "project_id": 5,
                        "group_id": 12,
                        "repository": "example/trial",
                        "pr_number": 42,
                        "head_sha": HEAD_SHA,
                        "merge_mode": "enqueue",
                        "base_ref": "main",
                    },
                    handler_fn=handler,
                )
                self.assertNotEqual(res.returncode, 0, f"expected failure for {label}")
                self.assertEqual(res.stdout.strip(), "")
                self.assertFalse(any(r["method"] == "PUT" for r in reqs))

    def test_direct_squash_intent_issues_put_merge_without_graphql(self) -> None:
        def handler(req: dict[str, Any]) -> tuple[int, Any]:
            if req["method"] == "PUT" and req["path"] == "/repos/example/trial/pulls/42/merge":
                return 200, {"sha": MERGE_SHA, "merged": True, "message": "Pull Request successfully merged"}
            raise AssertionError(f"unexpected request: {req}")

        result, requests = self._run_merge_step(
            intent={
                "node_id": 209,
                "project_id": 5,
                "group_id": 12,
                "repository": "example/trial",
                "pr_number": 42,
                "head_sha": HEAD_SHA,
                "merge_mode": "squash",
                "base_ref": "main",
            },
            handler_fn=handler,
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["method"], "PUT")
        self.assertEqual(requests[0]["path"], "/repos/example/trial/pulls/42/merge")
        self.assertEqual(requests[0]["body"], {"merge_method": "squash", "sha": HEAD_SHA})
        receipt = json.loads(result.stdout)
        self.assertTrue(receipt["merged"])
        self.assertEqual(receipt["sha"], MERGE_SHA)

    def test_project_direct_intent_without_group_id_squashes_without_graphql(self) -> None:
        workflow = _load_workflow()
        intent_schema = workflow["inputs"]["properties"]["intent"]
        self.assertNotIn("group_id", intent_schema["required"])
        self.assertNotIn("merge_mode", intent_schema["required"])
        self.assertNotIn("base_ref", intent_schema["required"])

        def handler(req: dict[str, Any]) -> tuple[int, Any]:
            if req["method"] == "PUT" and req["path"] == "/repos/example/trial/pulls/77/merge":
                return 200, {"sha": MERGE_SHA, "merged": True, "message": "Pull Request successfully merged"}
            raise AssertionError(f"unexpected request: {req}")

        result, requests = self._run_merge_step(
            intent={
                "node_id": 209,
                "project_id": 5,
                "repository": "example/trial",
                "pr_number": 77,
                "head_sha": HEAD_SHA,
            },
            handler_fn=handler,
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["method"], "PUT")
        self.assertEqual(requests[0]["path"], "/repos/example/trial/pulls/77/merge")
        self.assertEqual(requests[0]["body"], {"merge_method": "squash", "sha": HEAD_SHA})

    def test_unknown_merge_mode_fails_closed_without_any_github_write(self) -> None:
        def handler(req: dict[str, Any]) -> tuple[int, Any]:
            raise AssertionError(f"unexpected request on invalid merge_mode: {req}")

        result, requests = self._run_merge_step(
            intent={
                "node_id": 209,
                "project_id": 5,
                "group_id": 12,
                "repository": "example/trial",
                "pr_number": 42,
                "head_sha": HEAD_SHA,
            },
            handler_fn=handler,
            override_merge_mode="rebase",
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unsupported merge_mode", result.stderr)
        self.assertEqual(requests, [])

    def test_workflow_preserves_token_mint_and_cleanup_on_all_outcomes(self) -> None:
        workflow = _load_workflow()
        self.assertEqual(
            workflow["inputs"]["properties"]["kind"]["enum"],
            ["tasks.pr_merge", "project.pr_merge"],
        )
        jobs = {job["name"]: job for job in workflow["jobs"]}
        merge_steps = {step["name"]: step for step in jobs["merge"]["steps"]}
        cleanup_steps = {step["name"]: step for step in jobs["cleanup"]["steps"]}

        self.assertIn(STEP_NAME, merge_steps)
        self.assertEqual(merge_steps["Mint the token"]["task"]["workflowIdOrName"], "task-github-mint")
        self.assertEqual(cleanup_steps["Clean up the token"]["task"]["workflowIdOrName"], "task-github-cleanup")
        self.assertEqual(
            jobs["cleanup"]["dependsOn"],
            [{"job": "merge", "condition": {"type": "or", "conditions": [{"type": "completed"}, {"type": "skipped"}]}}],
        )
        self.assertIn(
            f'steps["{STEP_NAME}"].status == "succeeded"',
            cleanup_steps["Confirm the merge"]["task"]["expr"],
        )
        self.assertIn(
            'steps["Clean up the token"].status == "succeeded"',
            cleanup_steps["Confirm the merge"]["task"]["expr"],
        )


if __name__ == "__main__":
    unittest.main()
