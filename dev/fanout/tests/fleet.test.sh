#!/usr/bin/env bash
# Tests of dev/fanout/fanout-fleet.py: node:remove request bodies (offline+force, online with roles -> force,
# online without roles -> no body), operation:show polling, and guard refusal handling without looping.
#   bash dev/fanout/tests/fleet.test.sh
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)

python3 - "$HERE/fanout-fleet.py" <<'PY'
import http.server
import importlib.util
import json
import subprocess
import sys
import threading
import unittest
import urllib.parse
from pathlib import Path

spec = importlib.util.spec_from_file_location("fanout_fleet", Path(sys.argv[1]))
fleet = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fleet)


class MockGateway:
    """A fake inner Gateway. Lists of running Operations come from `running` ({node: [operation, ...]}, empty by default);
    every other request goes to `handler`."""

    def __init__(self, handler, running=None):
        self.handler = handler
        self.running = running or {}
        self.requests = []
        gateway = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def _handle(self):
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                body = json.loads(raw.decode()) if raw else None
                rec = {
                    "method": self.command,
                    "path": self.path,
                    "auth": self.headers.get("Authorization"),
                    "content_type": self.headers.get("Content-Type"),
                    "body": body,
                    "raw": raw,
                }
                gateway.requests.append(rec)
                url = urllib.parse.urlsplit(self.path)
                query = urllib.parse.parse_qs(url.query)
                if url.path == "/api/v1/operations" and query.get("status") == ["running"]:
                    status, payload = 200, {"data": gateway.running.get(query["node"][0], []), "meta": {"next_cursor": None}}
                else:
                    status, payload = gateway.handler(rec)
                self.send_response(status)
                if payload is not None:
                    encoded = json.dumps(payload).encode()
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(encoded)))
                    self.end_headers()
                    self.wfile.write(encoded)
                else:
                    self.send_header("Content-Length", "0")
                    self.end_headers()

            do_GET = _handle
            do_POST = _handle
            do_DELETE = _handle

            def log_message(self, format, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)

    def __enter__(self):
        self.thread.start()
        host, port = self.server.server_address
        self._old_api = fleet.API
        self._old_guest = fleet.guest
        fleet.API = f"http://{host}:{port}/api/v1"

        def fake_guest(name, *argv, check=True, input_text=None):
            if argv[0] != "curl":
                return self._old_guest(name, *argv, check=check)
            if name != "gateway":
                raise AssertionError(f"unexpected API request source: {name}")
            return subprocess.run(argv, capture_output=True, text=True, check=check, input=input_text)

        fleet.guest = fake_guest
        return self

    def __exit__(self, *exc):
        fleet.API = self._old_api
        fleet.guest = self._old_guest
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


class FleetRemoveTest(unittest.TestCase):
    def setUp(self):
        self._old_sleep = fleet.time.sleep
        self._old_poll = fleet.POLL_INTERVAL
        self._old_online_wait = fleet.ONLINE_WAIT
        fleet.time.sleep = lambda _s: None
        fleet.POLL_INTERVAL = 0
        fleet.ONLINE_WAIT = 0

    def tearDown(self):
        fleet.time.sleep = self._old_sleep
        fleet.POLL_INTERVAL = self._old_poll
        fleet.ONLINE_WAIT = self._old_online_wait

    def test_remove_offline_node_sends_offline_and_force_and_polls_operation(self):
        op_polls = [
            {"id": "op-rem-1", "kind": "node.remove", "status": "running", "poll_after_seconds": 0},
            {"id": "op-rem-1", "kind": "node.remove", "status": "succeeded", "poll_after_seconds": None},
        ]

        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-dev":
                return 200, {"data": {"name": "app-dev", "online": False, "roles": [{"role": "app-dev", "status": "active"}]}}
            if req["method"] == "DELETE" and req["path"] == "/api/v1/nodes/app-dev":
                return 202, {"data": {"id": "op-rem-1", "kind": "node.remove", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-rem-1":
                return 200, {"data": op_polls.pop(0)}
            raise AssertionError(f"unexpected request: {req}")

        with MockGateway(handle) as gw:
            fleet.remove("app-dev")

        deletes = [r for r in gw.requests if r["method"] == "DELETE"]
        self.assertEqual(len(deletes), 1)
        self.assertEqual(deletes[0]["body"], {"offline": True, "force": True})
        self.assertEqual(deletes[0]["content_type"], "application/json")
        self.assertTrue(all(r["auth"] is None for r in gw.requests))
        polls = [r for r in gw.requests if r["path"] == "/api/v1/operations/op-rem-1"]
        self.assertEqual(len(polls), 2)

    def test_remove_online_node_with_roles_sends_force(self):
        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                return 200, {"data": {"name": "app-prod", "online": True, "roles": [{"role": "app-prod", "status": "active"}]}}
            if req["method"] == "DELETE" and req["path"] == "/api/v1/nodes/app-prod":
                return 202, {"data": {"id": "op-rem-2", "kind": "node.remove", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-rem-2":
                return 200, {"data": {"id": "op-rem-2", "kind": "node.remove", "status": "succeeded", "poll_after_seconds": None}}
            raise AssertionError(f"unexpected request: {req}")

        with MockGateway(handle) as gw:
            fleet.remove("app-prod")

        deletes = [r for r in gw.requests if r["method"] == "DELETE"]
        self.assertEqual(len(deletes), 1)
        self.assertEqual(deletes[0]["body"], {"force": True})

    def test_remove_online_node_without_roles_sends_no_body(self):
        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                return 200, {"data": {"name": "app-prod", "online": True, "roles": []}}
            if req["method"] == "DELETE" and req["path"] == "/api/v1/nodes/app-prod":
                return 202, {"data": {"id": "op-rem-3", "kind": "node.remove", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-rem-3":
                return 200, {"data": {"id": "op-rem-3", "kind": "node.remove", "status": "succeeded", "poll_after_seconds": None}}
            raise AssertionError(f"unexpected request: {req}")

        with MockGateway(handle) as gw:
            fleet.remove("app-prod")

        deletes = [r for r in gw.requests if r["method"] == "DELETE"]
        self.assertEqual(len(deletes), 1)
        self.assertIsNone(deletes[0]["body"])
        self.assertEqual(deletes[0]["raw"], b"")

    def test_remove_204_and_404_succeed(self):
        for status in (204, 404):
            def handle(req, s=status):
                if req["method"] == "DELETE":
                    return s, (None if s == 204 else {"error": {"code": "not_found", "message": "gone"}})
                raise AssertionError(f"unexpected request: {req}")

            with MockGateway(handle) as gw:
                fleet.remove("app-dev", offline=True)
            self.assertEqual(len(gw.requests), 1)

    def test_remove_missing_node_skips_delete(self):
        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-dev":
                return 404, {"error": {"code": "not_found", "message": "node app-dev not found"}}
            raise AssertionError(f"unexpected request: {req}")

        with MockGateway(handle) as gw:
            fleet.remove("app-dev")
        self.assertEqual([r["method"] for r in gw.requests], ["GET"])

    def test_remove_refusal_guards_exit_clearly_without_looping(self):
        cases = [
            (409, "node.has_instances", "The Node still owns Instances.", "remove those records"),
            (409, "node.has_database_servers", "Remove the Node Database servers first.", "remove those records"),
            (409, "node.has_routes", "The Node is still referenced by Routes.", "remove those records"),
            (409, "node.has_firewall_rules", "The Node still owns firewall rules.", "remove those records"),
            (409, "node.has_processes", "The Node still owns Processes.", "remove those records"),
            (409, "node.gateway_removal_forbidden", "The gateway Node cannot be removed.", "HTTP 409"),
            (422, "node.confirmation_required", "Offline or role-shedding removal requires explicit force confirmation.", "HTTP 422"),
            (409, "node.busy", "node app-dev is already being removed", "HTTP 409"),
        ]
        for status, code, msg, expect_hint in cases:
            def handle(req, s=status, c=code, m=msg):
                if req["method"] == "DELETE":
                    return s, {"error": {"code": c, "message": m}}
                raise AssertionError(f"unexpected request: {req}")

            with MockGateway(handle) as gw:
                with self.assertRaises(SystemExit) as ctx:
                    fleet.remove("app-dev", offline=True)
            err = str(ctx.exception)
            self.assertIn(code, err)
            self.assertIn(msg, err)
            self.assertIn(expect_hint, err)
            self.assertEqual(len(gw.requests), 1, f"must not retry on {code}")

    def test_remove_operation_async_guard_failure_exits_clearly_without_looping(self):
        def handle(req):
            if req["method"] == "DELETE":
                return 202, {"data": {"id": "op-fail", "kind": "node.remove", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-fail":
                return 200, {
                    "data": {
                        "id": "op-fail",
                        "kind": "node.remove",
                        "status": "failed",
                        "error": "node.has_instances: The Node still owns Instances.",
                        "poll_after_seconds": None,
                    }
                }
            raise AssertionError(f"unexpected request: {req}")

        with MockGateway(handle) as gw:
            with self.assertRaises(SystemExit) as ctx:
                fleet.remove("app-dev", offline=True)

        err = str(ctx.exception)
        self.assertIn("node.has_instances", err)
        self.assertNotIn("None", err)
        self.assertEqual([r["method"] for r in gw.requests], ["DELETE", "GET"])

    def test_join_rejoins_offline_node_with_offline_force_and_waits(self):
        state = {"removed": False, "added": False, "role_added": False}
        remove_polls = [
            {"id": "op-rem", "kind": "node.remove", "status": "running", "poll_after_seconds": 0},
            {"id": "op-rem", "kind": "node.remove", "status": "succeeded", "poll_after_seconds": None},
        ]

        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                if not state["added"]:
                    return 200, {"data": {"name": "app-prod", "online": False, "roles": [{"role": "app-prod", "status": "active"}]}}
                roles = [{"role": "app-prod", "status": "active"}] if state["role_added"] else []
                return 200, {"data": {"name": "app-prod", "online": True, "roles": roles}}
            if req["method"] == "DELETE" and req["path"] == "/api/v1/nodes/app-prod":
                return 202, {"data": {"id": "op-rem", "kind": "node.remove", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-rem":
                op = remove_polls.pop(0)
                if op["status"] == "succeeded":
                    state["removed"] = True
                return 200, {"data": op}
            if req["method"] == "POST" and req["path"] == "/api/v1/nodes":
                self.assertTrue(state["removed"], "node:add ran before node:remove finished")
                self.assertEqual(req["body"]["wireguard_ip"], "10.232.2.13")
                state["added"] = True
                return 202, {"data": {"id": "op-add", "kind": "node.add", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-add":
                return 200, {"data": {"id": "op-add", "kind": "node.add", "status": "succeeded", "poll_after_seconds": None}}
            if req["method"] == "POST" and req["path"] == "/api/v1/nodes/app-prod/roles":
                state["role_added"] = True
                return 202, {"data": {"id": "op-role", "kind": "node.role.add", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-role":
                return 200, {"data": {"id": "op-role", "kind": "node.role.add", "status": "succeeded", "poll_after_seconds": None}}
            raise AssertionError(f"unexpected request: {req}")

        old_nodes = fleet.NODES
        old_guest = fleet.guest
        old_agent_current = fleet.agent_current
        old_agent_of = fleet.agent_of
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n: False
        fleet.agent_of = lambda _n: ("v1", "deadbeef")

        def fake_guest(_name, *argv, check=True):
            if argv[0] == "ssh-keygen":
                return subprocess.CompletedProcess(argv, 0, "256 SHA256:testfp root@app-prod (ED25519)\n", "")
            if argv[0] == "sh":
                return subprocess.CompletedProcess(argv, 0, "", "")
            if argv[0] == "id":
                return subprocess.CompletedProcess(argv, 0, "1000\n", "")
            raise AssertionError(f"unexpected guest call: {argv}")

        fleet.guest = fake_guest
        try:
            with MockGateway(handle) as gw:
                rc = fleet.join()
        finally:
            fleet.NODES = old_nodes
            fleet.guest = old_guest
            fleet.agent_current = old_agent_current
            fleet.agent_of = old_agent_of

        self.assertEqual(rc, 0)
        deletes = [r for r in gw.requests if r["method"] == "DELETE"]
        self.assertEqual(len(deletes), 1)
        self.assertEqual(deletes[0]["body"], {"offline": True, "force": True})

    def test_join_aborts_when_offline_remove_refused_by_guard(self):
        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                return 200, {"data": {"name": "app-prod", "online": False, "roles": [{"role": "app-prod", "status": "active"}]}}
            if req["method"] == "DELETE" and req["path"] == "/api/v1/nodes/app-prod":
                return 409, {"error": {"code": "node.has_instances", "message": "The Node still owns Instances."}}
            raise AssertionError(f"unexpected request: {req}")

        old_nodes = fleet.NODES
        old_agent_current = fleet.agent_current
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n: False
        try:
            with MockGateway(handle) as gw:
                with self.assertRaises(SystemExit) as ctx:
                    fleet.join()
        finally:
            fleet.NODES = old_nodes
            fleet.agent_current = old_agent_current

        self.assertIn("node.has_instances", str(ctx.exception))
        self.assertEqual([r["method"] for r in gw.requests if r["method"] != "GET"], ["DELETE"])


    def test_join_puts_the_gateways_agent_on_a_node_before_node_add(self):
        events = []

        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                events.append("get")
                if "add" not in events:
                    return 404, {"error": {"code": "node.not_found", "message": "no node"}}
                return 200, {"data": {"name": "app-prod", "online": True, "roles": [{"role": "app-prod", "status": "active"}]}}
            if req["method"] == "POST" and req["path"] == "/api/v1/nodes":
                events.append("add")
                return 202, {"data": {"id": "op-add", "kind": "node.add", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-add":
                return 200, {"data": {"id": "op-add", "kind": "node.add", "status": "succeeded", "poll_after_seconds": None}}
            raise AssertionError(f"unexpected request: {req}")

        def fake_agent_current(name):
            events.append(f"agent {name}")
            return True

        def fake_guest(_name, *argv, check=True):
            if argv[0] == "ssh-keygen":
                return subprocess.CompletedProcess(argv, 0, "256 SHA256:testfp root@app-prod (ED25519)\n", "")
            if argv[0] == "sh":
                return subprocess.CompletedProcess(argv, 0, "", "")
            if argv[0] == "id":
                return subprocess.CompletedProcess(argv, 0, "1000\n", "")
            raise AssertionError(f"unexpected guest call: {argv}")

        saved = (fleet.NODES, fleet.guest, fleet.agent_current, fleet.agent_of)
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = fake_agent_current
        fleet.agent_of = lambda _n: ("v1", "deadbeef")
        fleet.guest = fake_guest
        try:
            with MockGateway(handle):
                rc = fleet.join()
        finally:
            fleet.NODES, fleet.guest, fleet.agent_current, fleet.agent_of = saved

        self.assertEqual(rc, 0)
        self.assertEqual(events[0], "agent app-prod")
        self.assertLess(events.index("agent app-prod"), events.index("add"))
        self.assertEqual(events.count("agent app-prod"), 1)


    def test_join_waits_for_an_operation_left_running_on_the_node(self):
        events = []
        polls = [
            {"id": "op-old", "kind": "node.add", "status": "running", "poll_after_seconds": 0},
            {"id": "op-old", "kind": "node.add", "status": "failed", "error_code": "node.heartbeat_timeout",
             "poll_after_seconds": None},
        ]

        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-old":
                op = polls.pop(0)
                events.append(f"old {op['status']}")
                return 200, {"data": op}
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                roles = [{"role": "app-prod", "status": "active"}] if "role" in events else []
                return 200, {"data": {"name": "app-prod", "online": True, "roles": roles}}
            if req["method"] == "POST" and req["path"] == "/api/v1/nodes/app-prod/roles":
                self.assertIn("old failed", events, "node:role:add ran while the earlier Operation held the node")
                events.append("role")
                return 202, {"data": {"id": "op-role", "kind": "node.role.add", "status": "running"}}
            if req["method"] == "GET" and req["path"] == "/api/v1/operations/op-role":
                return 200, {"data": {"id": "op-role", "kind": "node.role.add", "status": "succeeded", "poll_after_seconds": None}}
            raise AssertionError(f"unexpected request: {req}")

        saved = (fleet.NODES, fleet.agent_current, fleet.agent_of)
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n: False
        fleet.agent_of = lambda _n: ("v1", "deadbeef")
        try:
            with MockGateway(handle, running={"app-prod": [{"id": "op-old", "kind": "node.add", "status": "running"}]}) as gw:
                rc = fleet.join()
        finally:
            fleet.NODES, fleet.agent_current, fleet.agent_of = saved

        self.assertEqual(rc, 0)
        self.assertEqual(events, ["old running", "old failed", "role"])
        self.assertEqual([r["path"] for r in gw.requests if r["method"] == "POST"], ["/api/v1/nodes/app-prod/roles"])


    def test_agent_current_guards_restart_when_service_not_installed(self):
        payload = b"fake-orbit-agent-binary"
        digest = fleet.sha256(payload)
        guest_cmds = []

        def fake_run(argv, **kwargs):
            if argv[:3] == ["incus", "file", "pull"]:
                return subprocess.CompletedProcess(argv, 0, payload, b"")
            if argv[:3] == ["incus", "file", "push"]:
                return subprocess.CompletedProcess(argv, 0, b"", b"")
            raise AssertionError(f"unexpected subprocess.run: {argv}")

        def fake_guest(name, *argv, check=True, input_text=None):
            guest_cmds.append((name, argv))
            return subprocess.CompletedProcess(argv, 0, "", "")

        saved = (fleet.agent_of, fleet.subprocess.run, fleet.guest)
        fleet.agent_of = lambda n: ("abc123456789", digest) if n == fleet.GATEWAY else (None, None)
        fleet.subprocess.run = fake_run
        fleet.guest = fake_guest
        try:
            changed = fleet.agent_current("app-dev")
        finally:
            fleet.agent_of, fleet.subprocess.run, fleet.guest = saved

        self.assertTrue(changed)
        self.assertEqual(len(guest_cmds), 1)
        cmd = guest_cmds[0][1][-1]
        self.assertIn("systemctl is-enabled -q orbit-agent.service", cmd)
        self.assertIn("systemctl restart orbit-agent.service", cmd)


suite = unittest.defaultTestLoader.loadTestsFromTestCase(FleetRemoveTest)
result = unittest.TextTestRunner(verbosity=2).run(suite)
sys.exit(0 if result.wasSuccessful() else 1)
PY
