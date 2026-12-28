#!/usr/bin/env bash
# Tests of dev/fanout/fanout-fleet.py: node:remove request bodies (offline+force, online with roles -> force,
# online without roles -> no body), operation:show polling, guard refusal handling without looping, and the running-binary
# attestation (a stale running process despite a matching symlink, MainPID 0 and other unobservable evidence), and the inner
# guests' journal cap and `apt-get clean` around the converge.
#   bash dev/fanout/tests/fleet.test.sh
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)

# fanout-proof.sh's side of the attestation: a stale or unobservable running binary refuses the proof.
bash "$HERE/tests/proof.test.sh"

python3 - "$HERE/fanout-fleet.py" <<'PY'
import contextlib
import os
import http.server
import io
import importlib.util
import json
import subprocess
import sys
import threading
import shutil
import tempfile
import unittest
from unittest.mock import patch, call
import urllib.parse
from pathlib import Path

spec = importlib.util.spec_from_file_location("fanout_fleet", Path(sys.argv[1]))
fleet = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fleet)


class MockHub:
    """A fake inner Hub. Lists of running Operations come from `running` ({node: [operation, ...]}, empty by default);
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
        self._old_inspect = fleet.inspect_guest
        fleet.time.sleep = lambda _s: None
        fleet.POLL_INTERVAL = 0
        fleet.ONLINE_WAIT = 0
        fleet.inspect_guest = lambda name: {"agent": ("v1", AGENT_BIN), "staged": AGENT_BIN,
                                            "digest": AGENT_BIN, "pid": 1, "problem": None}

    def tearDown(self):
        fleet.inspect_guest = self._old_inspect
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

        with MockHub(handle) as gw:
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

        with MockHub(handle) as gw:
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

        with MockHub(handle) as gw:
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

            with MockHub(handle) as gw:
                fleet.remove("app-dev", offline=True)
            self.assertEqual(len(gw.requests), 1)

    def test_remove_missing_node_skips_delete(self):
        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-dev":
                return 404, {"error": {"code": "not_found", "message": "node app-dev not found"}}
            raise AssertionError(f"unexpected request: {req}")

        with MockHub(handle) as gw:
            fleet.remove("app-dev")
        self.assertEqual([r["method"] for r in gw.requests], ["GET"])

    def test_remove_refusal_guards_exit_clearly_without_looping(self):
        cases = [
            (409, "node.has_instances", "The Node still owns Instances.", "remove those records"),
            (409, "node.has_database_servers", "Remove the Node Database servers first.", "remove those records"),
            (409, "node.has_routes", "The Node is still referenced by Routes.", "remove those records"),
            (409, "node.has_firewall_rules", "The Node still owns firewall rules.", "remove those records"),
            (409, "node.has_processes", "The Node still owns Processes.", "remove those records"),
            (409, "node.hub_removal_forbidden", "The Hub Node cannot be removed.", "HTTP 409"),
            (422, "node.confirmation_required", "Offline or role-shedding removal requires explicit force confirmation.", "HTTP 422"),
            (409, "node.busy", "node app-dev is already being removed", "HTTP 409"),
        ]
        for status, code, msg, expect_hint in cases:
            def handle(req, s=status, c=code, m=msg):
                if req["method"] == "DELETE":
                    return s, {"error": {"code": c, "message": m}}
                raise AssertionError(f"unexpected request: {req}")

            with MockHub(handle) as gw:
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

        with MockHub(handle) as gw:
            with self.assertRaises(SystemExit) as ctx:
                fleet.remove("app-dev", offline=True)

        err = str(ctx.exception)
        self.assertIn("node.has_instances", err)
        self.assertNotIn("None", err)
        self.assertEqual([r["method"] for r in gw.requests], ["DELETE", "GET"])

    def test_healthy_join_checks_running_work_without_repolling(self):
        def online(name):
            return {"online": True, "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}

        with (patch.object(fleet, "inspect_guest", wraps=fleet.inspect_guest) as agent,
              patch.object(fleet, "node", side_effect=online) as node,
              patch.object(fleet, "api", return_value=(200, {"data": []})) as api,
              patch.object(fleet, "wait_online", side_effect=AssertionError("duplicate poll"))):
            self.assertEqual(fleet.join(), 0)
            self.assertEqual(agent.call_args_list.count(call(fleet.HUB_GUEST)), 1)
            self.assertEqual(node.call_args_list, [call(name) for name in fleet.NODES])
            self.assertEqual(api.call_args_list, [
                call("GET", f"/operations?status=running&node={scope}&limit=50")
                for name in fleet.NODES for scope in (name, "*")])

    def test_settle_ignores_non_locking_wildcard_operations(self):
        def fake_api(method, path):
            self.assertEqual(method, "GET")
            if path == "/operations?status=running&node=app-dev&limit=50":
                return (200, {"data": []})
            if path == "/operations?status=running&node=*&limit=50":
                return (200, {"data": [{"id": "rollout-1", "kind": "provider.rollout"}]})
            raise AssertionError(f"unexpected path: {path}")

        with (patch.object(fleet, "api", side_effect=fake_api),
              patch.object(fleet, "follow") as follow):
            self.assertFalse(fleet.settle("app-dev"))
            follow.assert_not_called()

        def fake_api_with_converge(method, path):
            if path == "/operations?status=running&node=app-dev&limit=50":
                return (200, {"data": []})
            if path == "/operations?status=running&node=*&limit=50":
                return (200, {"data": [
                    {"id": "rollout-1", "kind": "provider.rollout"},
                    {"id": "conv-1", "kind": "node.converge"},
                ]})
            raise AssertionError(f"unexpected path: {path}")

        with (patch.object(fleet, "api", side_effect=fake_api_with_converge),
              patch.object(fleet, "follow") as follow):
            self.assertTrue(fleet.settle("app-dev"))
            follow.assert_called_once_with("conv-1", fleet.ROLE_WAIT, "app-dev earlier node.converge", must_succeed=False)

    def test_agents_reuses_only_stable_inspections(self):
        def online(name):
            return {"online": True, "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}

        for switched in (False, True):
            with (self.subTest(switched=switched),
                  patch.object(fleet, "node", side_effect=online),
                  patch.object(fleet, "agent_current", side_effect=[False, switched]),
                  patch.object(fleet, "inspect_fleet", wraps=fleet.inspect_fleet) as inspect):
                self.assertEqual(fleet.agents(), 0)
                self.assertEqual(inspect.call_count, 2 if switched else 1)

    def test_join_discards_attestation_after_waiting_for_work(self):
        def online(name):
            return {"online": True, "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}

        original = fleet.inspect_guest
        def inspect(name):
            result = original(name)
            if name == "app-dev" and settled.call_count == 2:
                result["digest"] = STALE_BIN
            return result

        with (patch.object(fleet, "settle", side_effect=[False, True]) as settled,
              patch.object(fleet, "inspect_guest", side_effect=inspect),
              patch.object(fleet, "node", side_effect=online),
              patch.object(fleet, "wait_online", side_effect=lambda name, bound: online(name))):
            self.assertEqual(fleet.join(), 1)

    def test_switched_agent_waits_and_inactive_role_is_repaired(self):
        active = {"online": True, "roles": [{"role": "app", "status": "active"}]}
        inactive = {"online": True, "roles": [{"role": "app", "status": "failed"}]}
        with (patch.object(fleet, "NODES", {"app": {"roles": ["app"]}}),
              patch.object(fleet, "agent_current", return_value=True),
              patch.object(fleet, "settle"), patch.object(fleet, "node", return_value=active),
              patch.object(fleet, "wait_online", side_effect=[inactive, inactive, active]),
              patch.object(fleet, "api", return_value=(202, {"data": {"id": "repair"}})) as api,
              patch.object(fleet, "follow")):
            self.assertEqual(fleet.join(), 0)
            api.assert_called_once_with("POST", "/nodes/app/roles", {"role": "app"})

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
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n, _hub, _running: False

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
            with MockHub(handle) as gw:
                rc = fleet.join()
        finally:
            fleet.NODES = old_nodes
            fleet.guest = old_guest
            fleet.agent_current = old_agent_current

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
        fleet.agent_current = lambda _n, _hub, _running: False
        try:
            with MockHub(handle) as gw:
                with self.assertRaises(SystemExit) as ctx:
                    fleet.join()
        finally:
            fleet.NODES = old_nodes
            fleet.agent_current = old_agent_current

        self.assertIn("node.has_instances", str(ctx.exception))
        self.assertEqual([r["method"] for r in gw.requests if r["method"] != "GET"], ["DELETE"])


    def test_join_puts_the_hubs_agent_on_a_node_before_node_add(self):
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

        def fake_agent_current(name, gateway, running):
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

        saved = (fleet.NODES, fleet.guest, fleet.agent_current)
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = fake_agent_current
        fleet.guest = fake_guest
        try:
            with MockHub(handle):
                rc = fleet.join()
        finally:
            fleet.NODES, fleet.guest, fleet.agent_current = saved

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

        saved = (fleet.NODES, fleet.agent_current)
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n, _hub, _running: False
        try:
            with MockHub(handle, running={"app-prod": [{"id": "op-old", "kind": "node.add", "status": "running"}]}) as gw:
                rc = fleet.join()
        finally:
            fleet.NODES, fleet.agent_current = saved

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

        saved = (fleet.subprocess.run, fleet.guest)
        fleet.subprocess.run = fake_run
        fleet.guest = fake_guest
        try:
            changed = fleet.agent_current("app-dev", ("abc123456789", digest), {"agent": (None, None)})
        finally:
            fleet.subprocess.run, fleet.guest = saved

        self.assertTrue(changed)
        self.assertEqual(len(guest_cmds), 1)
        cmd = guest_cmds[0][1][-1]
        self.assertIn("systemctl is-enabled -q orbit-agent.service", cmd)
        self.assertIn("systemctl restart orbit-agent.service", cmd)


GW_BIN = "a" * 64
AGENT_BIN = "b" * 64
STALE_BIN = "c" * 64


class FakeGuests:
    """Answer one batched shell inspection per guest from PID and digest tables."""

    def __init__(self, pids, files):
        self.pids, self.files, self.calls = pids, files, []

    def __call__(self, name, *argv, check=True, input_text=None):
        self.calls.append((name, argv))
        if argv[:3] == ("sh", "-c", fleet.INSPECT):
            unit, staged, agent, _ = argv[-4:]
            pid = self.pids.get((name, unit), "")
            values = ["v1", self.files.get((name, agent), ""), self.files.get((name, staged), ""),
                      pid, self.files.get((name, f"/proc/{pid}/exe"), "")]
            return subprocess.CompletedProcess(argv, 0, "\n".join(values) + "\n", "")
        if argv[0] == "systemctl" and argv[1] == "restart":
            return subprocess.CompletedProcess(argv, 0, "", "")
        raise AssertionError(f"unexpected guest call in {name}: {argv}")


def healthy_guests():
    pids = {("gateway", "orbit-hub.service"): "101", ("app-dev", "orbit-agent.service"): "202",
            ("app-prod", "orbit-agent.service"): "303"}
    files = {("gateway", "/opt/orbit-runtime/current/bin/orbit-hub"): GW_BIN,
             ("gateway", "/opt/orbit-agent/current/bin/orbit-agent"): AGENT_BIN,
             ("gateway", "/proc/101/exe"): GW_BIN, ("app-dev", "/proc/202/exe"): AGENT_BIN,
             ("app-prod", "/proc/303/exe"): AGENT_BIN}
    for name in ("app-dev", "app-prod"):
        files[(name, "/opt/orbit-agent/current/bin/orbit-agent")] = AGENT_BIN
    return pids, files


class AttestTest(unittest.TestCase):
    def setUp(self):
        self._saved = (fleet.guest, fleet.NODES)
        fleet.NODES = {"app-dev": {"host": "10.232.2.12", "roles": ["app-dev"]},
                       "app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}

    def tearDown(self):
        fleet.guest, fleet.NODES = self._saved

    def run_attest(self, pids, files, nodes=None):
        fleet.guest = FakeGuests(pids, files)
        return fleet.attest(nodes)

    def by_guest(self, evidence):
        return {p["guest"]: p for p in evidence["processes"]}

    def test_follow_fast_window_and_deadline(self):
        waits = []
        response = (200, {"data": {"status": "running", "poll_after_seconds": 2}})
        with (patch.object(fleet, "api", return_value=response),
              patch.object(fleet.time, "monotonic", side_effect=lambda: sum(waits)),
              patch.object(fleet.time, "sleep", side_effect=waits.append),
              self.assertRaisesRegex(SystemExit, "still running")):
            fleet.follow("op", 12.5, "test")
        self.assertEqual(waits, [0.25] * 40 + [2, 0.5])

    def test_guest_reads_overlap(self):
        barrier = threading.Barrier(3)
        guests = FakeGuests(*healthy_guests())

        def concurrent(*args, **kwargs):
            barrier.wait(timeout=5)
            return guests(*args, **kwargs)

        fleet.guest = concurrent
        self.assertEqual(fleet.attest()[0], 0)
        self.assertEqual(len(guests.calls), 3)

    def test_inspection_hashes_live_exe_only_when_needed(self):
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / "sleep"
            shutil.copy("/bin/sleep", binary)
            with subprocess.Popen([binary, "30"]) as process:
                try:
                    exe = f"/proc/{process.pid}/exe"
                    def inspect(extra=""):
                        script = (f"systemctl() {{ echo {process.pid}; }}\n"
                                  'sha256sum() { echo "$1" >&2; command sha256sum "$1"; }\n'
                                  + extra + fleet.INSPECT)
                        result = subprocess.run(["sh", "-c", script, "inspect", "unit", binary, binary, binary],
                                                capture_output=True, text=True, check=True)
                        return result.stdout.splitlines(), result.stderr.splitlines()

                    fields, hashes = inspect()
                    self.assertEqual(hashes, ["/proc/self/fd/3"])
                    self.assertEqual(fields[4], fleet.sha256(binary.read_bytes()))
                    self.assertEqual(inspect("stat() { return 1; }\n")[1], ["/proc/self/fd/3", exe])
                    binary.unlink()
                    binary.write_bytes(b"replacement")
                    replaced, hashes = inspect()
                    self.assertEqual(hashes, ["/proc/self/fd/3", exe])
                    self.assertNotEqual(replaced[2], replaced[4])
                    self.assertEqual(replaced[4], fields[4])
                    binary.unlink()
                    missing, _ = inspect()
                    self.assertEqual(missing[2], "")
                    self.assertEqual(missing[4], fields[4])
                finally:
                    process.terminate()

    def test_every_process_running_its_staged_binary_passes(self):
        code, evidence = self.run_attest(*healthy_guests())
        self.assertEqual(code, 0)
        self.assertTrue(evidence["ok"])
        procs = self.by_guest(evidence)
        self.assertEqual(procs["gateway"]["role"], "hub")
        self.assertEqual(procs["gateway"]["unit"], "orbit-hub.service")
        self.assertEqual(procs["gateway"]["running_sha256"], GW_BIN)
        self.assertEqual(procs["app-dev"]["role"], "technician")
        self.assertEqual(procs["app-dev"]["pid"], 202)
        self.assertEqual({p["status"] for p in evidence["processes"]}, {"ok"})
        self.assertCountEqual([n for n, _ in fleet.guest.calls], ["gateway", "app-dev", "app-prod"])

    def test_stale_agent_despite_matching_symlink_fails(self):
        pids, files = healthy_guests()
        # app-prod's `current` points at the right build, but the process still runs the old one.
        files[("app-prod", "/opt/orbit-agent/current/bin/orbit-agent")] = AGENT_BIN
        files[("app-prod", "/proc/303/exe")] = STALE_BIN
        code, evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_STALE)
        self.assertFalse(evidence["ok"])
        self.assertIn("stale", evidence["failure"])
        self.assertIn("infrastructure", evidence["failure"])
        proc = self.by_guest(evidence)["app-prod"]
        self.assertEqual(proc["status"], "stale")
        self.assertEqual(proc["running_sha256"], STALE_BIN)
        self.assertEqual(proc["expected_sha256"], AGENT_BIN)
        self.assertEqual(self.by_guest(evidence)["app-dev"]["status"], "ok")
        lines = "\n".join(fleet.attest_lines(evidence))
        self.assertIn("FAIL  app-prod", lines)
        self.assertIn("stale binary", lines)

    def test_stale_hub_despite_matching_version_fails(self):
        pids, files = healthy_guests()
        files[("gateway", "/proc/101/exe")] = STALE_BIN
        code, evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_STALE)
        self.assertEqual(self.by_guest(evidence)["gateway"]["status"], "stale")

    def test_main_pid_zero_is_an_unobservable_infrastructure_failure(self):
        pids, files = healthy_guests()
        pids[("app-dev", "orbit-agent.service")] = "0"
        code, evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_UNOBSERVABLE)
        self.assertIn("unobservable", evidence["failure"])
        proc = self.by_guest(evidence)["app-dev"]
        self.assertEqual(proc["status"], "unobservable")
        self.assertEqual(proc["pid"], 0)
        self.assertIsNone(proc["running_sha256"])
        self.assertIn("MainPID 0", proc["problem"])
        self.assertIn("infrastructure failure", "\n".join(fleet.attest_lines(evidence)))

    def test_unobservable_wins_over_stale(self):
        pids, files = healthy_guests()
        files[("app-prod", "/proc/303/exe")] = STALE_BIN
        pids[("gateway", "orbit-hub.service")] = "0"
        code, _evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_UNOBSERVABLE)

    def test_unreadable_exe_systemctl_failure_and_missing_staged_binary_are_unobservable(self):
        pids, files = healthy_guests()
        del files[("app-dev", "/proc/202/exe")]
        code, evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_UNOBSERVABLE)
        self.assertIn("/proc/202/exe", self.by_guest(evidence)["app-dev"]["problem"])

        pids, files = healthy_guests()
        del pids[("app-prod", "orbit-agent.service")]
        code, evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_UNOBSERVABLE)
        self.assertIn("systemctl show", self.by_guest(evidence)["app-prod"]["problem"])

        pids, files = healthy_guests()
        pids[("app-prod", "orbit-agent.service")] = "garbage"
        code, _evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_UNOBSERVABLE)

        pids, files = healthy_guests()
        del files[("gateway", "/opt/orbit-agent/current/bin/orbit-agent")]
        code, evidence = self.run_attest(pids, files)
        self.assertEqual(code, fleet.EXIT_UNOBSERVABLE)
        self.assertEqual(self.by_guest(evidence)["app-dev"]["status"], "unobservable")
        self.assertEqual(self.by_guest(evidence)["gateway"]["status"], "ok")

    def test_only_participating_nodes_are_attested(self):
        pids, files = healthy_guests()
        pids[("app-prod", "orbit-agent.service")] = "0"
        code, evidence = self.run_attest(pids, files, nodes=["app-dev"])
        self.assertEqual(code, 0)
        self.assertEqual(sorted(self.by_guest(evidence)), ["app-dev", "gateway"])

    def test_check_fails_on_a_stale_running_agent_with_a_matching_symlink(self):
        pids, files = healthy_guests()
        files[("app-dev", "/proc/202/exe")] = STALE_BIN
        saved = (fleet.wait_online)
        fleet.wait_online = lambda name, _b: {"name": name, "online": True,
                                              "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}
        fleet.guest = FakeGuests(pids, files)
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                rc = fleet.check()
        finally:
            fleet.wait_online = saved
        self.assertEqual(rc, 1)
        self.assertIn("ok    app-dev", out.getvalue())
        self.assertIn("FAIL  app-dev   orbit-agent.service", out.getvalue())

    def test_check_fails_when_the_staged_agent_differs_from_the_hubs(self):
        saved = fleet.wait_online
        fleet.wait_online = lambda name, _b: {"name": name, "online": True,
                                              "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}
        pids, files = healthy_guests()
        files[("app-dev", "/opt/orbit-agent/current/bin/orbit-agent")] = STALE_BIN
        fleet.guest = FakeGuests(pids, files)
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                rc = fleet.check()
        finally:
            fleet.wait_online = saved
        self.assertEqual(rc, 1)
        self.assertIn("FAIL  app-dev", out.getvalue())

    def test_agent_current_restarts_a_stale_running_agent_when_current_matches(self):
        pids, files = healthy_guests()
        files[("app-dev", "/proc/202/exe")] = STALE_BIN
        fleet.guest = FakeGuests(pids, files)
        changed = fleet.agent_current("app-dev", ("v1", AGENT_BIN), fleet.inspect_guest("app-dev"))
        self.assertTrue(changed)
        self.assertIn(("app-dev", ("systemctl", "restart", "orbit-agent.service")), fleet.guest.calls)

    def test_agent_current_leaves_a_matching_running_agent_alone(self):
        fleet.guest = FakeGuests(*healthy_guests())
        changed = fleet.agent_current("app-dev", ("v1", AGENT_BIN), fleet.inspect_guest("app-dev"))
        self.assertFalse(changed)
        self.assertFalse([c for c in fleet.guest.calls if c[1][:2] == ("systemctl", "restart")])


spec = importlib.util.spec_from_file_location("retention", Path(sys.argv[1]).with_name("agent-retention.py"))
retention = importlib.util.module_from_spec(spec)
spec.loader.exec_module(retention)


class RetentionTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name)
        self.root, self.state, self.proc = base / "agent", base / "state", base / "proc"
        self.state.mkdir()
        self.ids = [f"{i:012x}" for i in range(96)]
        for idx, name in enumerate(self.ids):
            binary = self.root / name / "bin/orbit-agent"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"synthetic executable")
            binary.chmod(0o755)
            os.utime(binary.parents[1], (idx, idx))
        (self.root / "current").symlink_to(self.ids[0])
        self.process(100, 0)
        self.pid = self.enterContext(patch.object(retention.subprocess, "check_output", return_value="100\n"))

    def process(self, pid, idx):
        exe = self.proc / str(pid) / "exe"
        exe.parent.mkdir(parents=True)
        exe.symlink_to(self.root / self.ids[idx] / "bin/orbit-agent")

    def prune(self):
        retention.prune(*self.ids[:2], self.root, self.state, self.proc)

    def remaining(self):
        return [i for i, name in enumerate(self.ids) if (self.root / name).is_dir()]

    def test_limit_with_old_agent_proxy_rollback_and_newest(self):
        self.process(200, 2)
        # As in the disposable Swamp fleet, obsolete builds can share an executable.
        other = self.root / self.ids[5] / "bin/orbit-agent"
        other.unlink()
        other.hardlink_to(self.root / self.ids[4] / "bin/orbit-agent")
        (self.state / "agent-install.json").write_text(json.dumps({"version": self.ids[0], "previous": self.ids[3]}))
        os.utime(self.root / self.ids[94], (95, 95))
        self.prune()
        self.prune()
        self.assertEqual(self.remaining(), [0, 1, 2, 3, 94])

    def test_protections_can_exceed_limit(self):
        (self.root / "current").unlink()
        (self.root / "current").symlink_to(self.ids[2])
        self.process(201, 3)
        (self.state / "agent-install-plan-123.json").write_text(json.dumps(
            {"version": self.ids[4], "previous": self.ids[5], "recovery_version": self.ids[6]}))
        self.prune()
        self.assertEqual(self.remaining(), list(range(7)))

    def test_links_incomplete_entries_and_unrelated_files(self):
        outside = self.root.parent / "other"
        outside.mkdir()
        marker = outside / "marker"
        marker.touch()
        (self.root / self.ids[4] / "extra").symlink_to(outside)
        os.utime(self.root / self.ids[4], (4, 4))
        (self.root / "aaaaaaaaaaaa").symlink_to(outside)
        (self.root / "bbbbbbbbbbbb").mkdir()
        (self.root / "bbbbbbbbbbbb/bin").symlink_to(self.root / self.ids[0] / "bin")
        (self.root / "cccccccccccc/bin").mkdir(parents=True)
        (self.root / "cccccccccccc/bin/orbit-agent").symlink_to(self.root / self.ids[0] / "bin/orbit-agent")
        (self.root / "dddddddddddd").touch()
        (self.root / "eeeeeeeeeeee").mkdir()
        for name in ("ffffffffffff", "ABCDEF123456", ".stage", "0123456789abc"):
            shutil.copytree(self.root / self.ids[0], self.root / name)
        (self.root / "ffffffffffff/bin/orbit-agent").chmod(0o644)
        unrelated = set(self.root.iterdir()) - {self.root / name for name in self.ids}
        self.prune()
        self.assertTrue(marker.exists())
        self.assertTrue(unrelated.issubset(self.root.iterdir()))
        self.assertEqual(self.remaining(), [0, 1, 93, 94, 95])
        retention.prune(*self.ids[:2], outside / "missing", self.state, self.proc)
        link = outside / "link"
        link.symlink_to(self.root)
        with self.assertRaises(OSError):
            retention.prune(*self.ids[:2], link, self.state, self.proc)

    def test_uncertain_protections_leave_every_build(self):
        current = self.root / "current"
        for bad in ("../other", "abcdefabcdef", None):
            current.unlink()
            if bad:
                current.symlink_to(bad)
            with self.assertRaises((ValueError, OSError)):
                self.prune()
            if bad:
                current.unlink()
            current.symlink_to(self.ids[0])
        plan = self.state / "agent-install-plan.json"
        plan.write_text("{")
        with self.assertRaises(ValueError):
            self.prune()
        plan.unlink()
        (self.proc / "202").mkdir()
        with self.assertRaises(OSError):
            self.prune()
        self.assertEqual(len(self.remaining()), 96)

    def test_a_surviving_proxy_cannot_stand_in_for_the_agent(self):
        self.process(201, 3)
        for pid in ("0", "999", "unknown"):
            self.pid.return_value = pid
            with self.assertRaises(ValueError):
                self.prune()
            self.assertEqual(len(self.remaining()), 96)

    def test_recheck_before_each_deletion(self):
        original = shutil.rmtree
        def change(name, **kwargs):
            original(name, **kwargs)
            if name == self.ids[2]:
                self.process(203, 3)
                current = self.root / "current"
                current.unlink()
                current.symlink_to(self.ids[4])
                (self.root / self.ids[5] / "bin/orbit-agent").chmod(0o644)
        with patch.object(retention.shutil, "rmtree", side_effect=change):
            self.prune()
        self.assertEqual(self.remaining(), [0, 1, 3, 4, 5, 93, 94, 95])


class PublishTest(unittest.TestCase):
    def publish(self, command, failure=None, defer=False):
        before, new = "0123456789ab", "123456789abc"
        payload = b"synthetic build"
        digest = fleet.sha256(payload)
        online = {"online": True, "roles": [{"role": "app-dev", "status": "active"}]}
        calls = []

        def inspect(nodes):
            live = digest if calls and failure != "attest" else STALE_BIN
            return {"gateway": {"agent": (new, digest), "digest": GW_BIN, "staged": GW_BIN, "pid": 1},
                    "app-dev": {"agent": (new, digest) if calls else ("stale", STALE_BIN), "digest": live, "pid": 2}}

        def guest(name, *argv, **kwargs):
            self.assertEqual(name, "app-dev")
            if argv[0] == "sh":
                self.assertLess(argv[-1].index("readlink -n current"), argv[-1].index("mv -T"))
                calls.append("switch")
                if failure == "switch":
                    raise subprocess.CalledProcessError(1, ["switch"])
                return subprocess.CompletedProcess(argv, 0, before, "")
            self.assertEqual(argv[:3], ("python3", "-I", "-c"))
            self.assertEqual(argv[3], Path(retention.__file__).read_text())
            self.assertEqual(argv[4:], (new, before))
            calls.append("cleanup")
            if failure == "cleanup":
                raise OSError("private diagnostic")

        output = io.StringIO()
        with (patch.object(fleet, "NODES", {"app-dev": {"roles": ["app-dev"]}}),
              patch.object(fleet, "inspect_fleet", side_effect=inspect),
              patch.object(fleet, "node", return_value=online),
              patch.object(fleet, "settle", return_value=False),
              patch.object(fleet, "add"),
              patch.object(fleet, "wait_online", return_value=None if failure == "heartbeat" else online),
              patch.object(fleet.time, "sleep"), patch.object(fleet, "guest", side_effect=guest),
              patch.object(fleet.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, payload)),
              contextlib.redirect_stdout(output)):
            if failure in ("heartbeat", "switch"):
                with self.assertRaises(SystemExit if failure == "heartbeat" else subprocess.CalledProcessError):
                    command()
            else:
                result = command(defer=True) if defer else command()
                self.assertEqual(result, int(failure == "attest"))
        if defer:
            self.assertIn(f"published app-dev {new} {before}", output.getvalue())
        if failure == "cleanup":
            self.assertIn("cleanup incomplete", output.getvalue())
            self.assertNotIn("private diagnostic", output.getvalue())
        self.assertEqual(calls, ["switch", "cleanup"] if failure in (None, "cleanup") and not defer else ["switch"])

    def test_proof_gates_both_publishers(self):
        for command in (fleet.agents, fleet.join):
            for failure in (None, "switch", "heartbeat", "attest", "cleanup"):
                with self.subTest(path=command.__name__, failure=failure):
                    self.publish(command, failure)
        self.publish(fleet.join, defer=True)

    def test_online_from_before_the_restart_is_not_a_heartbeat(self):
        after = fleet.datetime.fromisoformat("2026-01-01T00:00:00Z")
        with patch.object(fleet, "node", return_value={"online": True, "last_seen": after.isoformat()}):
            self.assertIsNone(fleet.wait_online("app-dev", 0, after=after))

    def test_read_only_checks_never_prune(self):
        guests = FakeGuests(*healthy_guests())
        with (patch.object(fleet, "guest", side_effect=guests),
              patch.object(fleet, "wait_online", side_effect=lambda n, _: {"online": True, "roles": [
                  {"role": r, "status": "active"} for r in fleet.NODES[n]["roles"]]})):
            self.assertEqual(fleet.check(), 0)
            self.assertEqual(fleet.attest()[0], 0)
        self.assertTrue(all(argv[:3] == ("sh", "-c", fleet.INSPECT) for _, argv in guests.calls))



class GuestDiskTest(unittest.TestCase):
    """converge's journal cap and apt-get clean, with the real guest scripts over one folder per guest. A fake `incus` runs
    them with fake systemctl, journalctl and apt-get, which log to one file and fail where fail/<guest>.<tool> exists."""

    SECRET = "token=synthetic-secret"
    CAP = ["systemctl restart systemd-journald", "journalctl --rotate --vacuum-size=100M"]
    TOOLS = {
        # The outer incus (--project) runs its command here; the inner one runs it in the guest's folder.
        "incus": """
if [ "$1" = --project ]; then
    [ "$3" = exec ] || exit 0
    while [ "$1" != -- ]; do shift; done; shift
    [ "$1" != /usr/local/sbin/fanout-fleet ] || { shift; exec python3 "$FLEET_PY" "$@"; }
    exec "$@"
fi
[ "$1 $3" = "exec --" ] || exit 64
export GUEST=$2; shift 3
[ ! -e "$BOX/fail/$GUEST.stopped" ] || { echo "Error: Instance is not running $SECRET" >&2; exit 1; }
for arg do
    shift
    [ "$arg" != /etc/systemd/journald.conf.d ] || arg=$BOX/$GUEST$arg
    set -- "$@" "$arg"
done
exec "$@"
""",
        "systemctl": """
echo "$GUEST systemctl $*" >>"$BOX/log"
[ ! -e "$BOX/fail/$GUEST.systemctl" ] || { echo "$SECRET"; echo "$SECRET" >&2; exit 5; }
""",
        "journalctl": """
echo "$GUEST journalctl $*" >>"$BOX/log"
[ ! -e "$BOX/fail/$GUEST.journalctl" ] || { echo "$SECRET"; echo "$SECRET" >&2; exit 6; }
""",
        "apt-get": """
echo "$GUEST apt-get $*" >>"$BOX/log"
if [ -e "$BOX/fail/$GUEST.apt-get" ]; then
    echo "E: Could not get lock /var/cache/apt/archives/lock. It is held by process 7 ($SECRET)" >&2
    exit 100
fi
[ "$*" != clean ] || rm -f "$BOX/$GUEST"/var/cache/apt/archives/*.deb
""",
    }

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.box = Path(folder.name)
        (self.box / "bin").mkdir()
        (self.box / "fail").mkdir()
        for name, body in self.TOOLS.items():
            tool = self.box / "bin" / name
            tool.write_text("#!/bin/sh" + body)
            tool.chmod(0o755)
        self.guests = [fleet.HUB_GUEST, *fleet.NODES]
        for name in self.guests:
            for path in ("var/cache/apt/archives/a.deb", "var/lib/apt/lists/InRelease"):
                (self.box / name / path).parent.mkdir(parents=True)
                (self.box / name / path).write_text("x")
        env = {"BOX": str(self.box), "SECRET": self.SECRET, "FLEET_PY": sys.argv[1],
               "PATH": f"{self.box / 'bin'}:{os.environ['PATH']}"}
        for change in (patch.dict(os.environ, env), patch.object(fleet, "api", side_effect=self.api),
                       patch.object(fleet, "check", return_value=0)):
            change.start()
            self.addCleanup(change.stop)

    def api(self, method, path, body=None):
        if method == "POST":
            self.assertEqual((path, body), ("/nodes/converge", {"nodes": list(fleet.NODES), "full": True}))
            with (self.box / "log").open("a") as log:
                log.write("hub converge\n")
            return 202, {"data": {"id": "op"}}
        return 200, {"data": {"kind": "node.converge", "status": "succeeded"}}

    def converge(self):
        """The log of one converge, and its error (None when it succeeded)."""
        log = self.box / "log"
        log.write_text("")
        out, error = io.StringIO(), None
        with contextlib.redirect_stdout(out):
            try:
                self.assertEqual(fleet.converge(), 0)
            except SystemExit as e:
                error = str(e)
        self.assertNotIn("synthetic-secret", out.getvalue() + (error or ""))
        return log.read_text().splitlines(), error

    def ran(self, log, name):
        return [line.removeprefix(f"{name} ") for line in log if line.startswith(f"{name} ")]

    def drop_in(self, name):
        return self.box / name / "etc/systemd/journald.conf.d/10-orbit-size.conf"

    def break_tool(self, name, tool):
        marker = self.box / "fail" / f"{name}.{tool}"
        marker.touch()
        return marker

    def test_every_guest_is_capped_before_the_converge_and_cleaned_after_it(self):
        log, error = self.converge()
        self.assertIsNone(error)
        middle = log.index("hub converge")
        for name in self.guests:
            self.assertEqual(self.drop_in(name).read_text(), "[Journal]\nSystemMaxUse=100M\n")
            self.assertEqual(self.ran(log[:middle], name), self.CAP)
            self.assertEqual(self.ran(log[middle:], name), ["apt-get clean"])
            self.assertFalse((self.box / name / "var/cache/apt/archives/a.deb").exists())
            self.assertEqual((self.box / name / "var/lib/apt/lists/InRelease").read_text(), "x")

    def test_a_settled_guest_restarts_nothing_until_its_drop_in_changes(self):
        self.converge()
        log, error = self.converge()
        self.assertIsNone(error)
        self.assertEqual([line for line in log if "journal" in line], [])
        self.drop_in("app-dev").write_text("[Journal]\n")
        log, error = self.converge()
        self.assertIsNone(error)
        self.assertIn("SystemMaxUse=100M", self.drop_in("app-dev").read_text())
        self.assertEqual([line for line in log if "journal" in line], [f"app-dev {step}" for step in self.CAP])

    def test_a_drop_in_without_the_settled_record_is_finished(self):
        self.drop_in(fleet.HUB_GUEST).parent.mkdir(parents=True)
        self.drop_in(fleet.HUB_GUEST).write_text("[Journal]\nSystemMaxUse=100M\n")
        log, error = self.converge()
        self.assertIsNone(error)
        self.assertEqual(self.ran(log, fleet.HUB_GUEST)[:2], self.CAP)

    def test_a_failed_restart_or_vacuum_is_finished_by_the_next_converge(self):
        for tool, words in (("systemctl", "cannot restart systemd-journald (exit 5)"),
                            ("journalctl", "cannot vacuum the journal (exit 6)")):
            for earlier in ("no cap", "a settled cap that drifted"):
                with self.subTest(tool=tool, earlier=earlier):
                    for name in self.guests:
                        shutil.rmtree(self.box / name / "etc", ignore_errors=True)
                    if earlier != "no cap":
                        self.converge()
                        self.drop_in("app-prod").write_text("[Journal]\n")
                    marker = self.break_tool("app-prod", tool)
                    log, error = self.converge()
                    self.assertEqual(error, f"app-prod: the journal cap failed: {words}")
                    self.assertNotIn("hub converge", log)
                    self.assertIn("SystemMaxUse=100M", self.drop_in("app-prod").read_text())
                    marker.unlink()
                    log, error = self.converge()
                    self.assertIsNone(error)
                    self.assertEqual([line for line in log if "journal" in line], [f"app-prod {s}" for s in self.CAP])

    def test_a_stopped_guest_fails_by_name_after_the_others_are_capped(self):
        self.break_tool("app-dev", "stopped")
        log, error = self.converge()
        self.assertEqual(error, "app-dev: the journal cap failed: the guest is not running")
        self.assertNotIn("hub converge", log)
        for name in (fleet.HUB_GUEST, "app-prod"):
            self.assertEqual(self.ran(log, name), self.CAP)

    def test_a_held_apt_lock_fails_the_converge(self):
        self.break_tool(fleet.HUB_GUEST, "apt-get")
        log, error = self.converge()
        self.assertEqual(error, f"{fleet.HUB_GUEST}: apt-get clean failed: another process holds the APT "
                                "lock /var/cache/apt/archives/lock")
        self.assertIn("hub converge", log)

    def test_wait_fleet_frees_the_journals_before_the_hub_is_healthy(self):
        # The Hub answers only once every guest's journal is vacuumed: a full inner volume keeps NATS and the Hub down.
        script = r"""
. "$1/fanout-common.sh"
sleep() { SECONDS=$((SECONDS + 20)); }
wait_outer_systemd() { :; }
hub_health() { [ "$(grep -c 'journalctl --rotate --vacuum-size=100M' "$BOX/log")" = 3 ]; }
hub_env_ensure() { echo hub_env_ensure >>"$BOX/log"; }
hub_db_ready() { echo hub_db_ready >>"$BOX/log"; }
nats_auth_ensure() { echo nats_auth_ensure >>"$BOX/log"; }
hub_unit_fix() { echo hub_unit_fix >>"$BOX/log"; }
wait_fleet c 120
"""
        (self.box / "log").write_text("")
        run = subprocess.run(["bash", "-c", script, "t", str(Path(sys.argv[1]).parent)], capture_output=True, text=True,
                             env={**os.environ, "FANOUT_HOST": "beast", "PROG": "t"})
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        log = (self.box / "log").read_text().splitlines()
        self.assertEqual(log[-4:], ["hub_env_ensure", "hub_db_ready", "nats_auth_ensure", "hub_unit_fix"])
        for name in self.guests:
            self.assertEqual(self.ran(log[:-4], name), self.CAP)


suite = unittest.TestSuite()
for case in (FleetRemoveTest, AttestTest, RetentionTest, PublishTest, GuestDiskTest):
    suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(case))
result = unittest.TextTestRunner(verbosity=2).run(suite)
sys.exit(0 if result.wasSuccessful() else 1)
PY

# Exercise the real publication and guest restart logic with local files and fake units.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export RT_TEST="$tmp/runtime" PATH="$tmp:$PATH"
mkdir -p "$RT_TEST/cache" "$tmp/release"
sed -e "s|^RT=.*|RT=$RT_TEST|" -e "s|^AG=.*|AG=$tmp/agent|" -e "s|^SRC=.*|SRC=$tmp/release|" \
    -e "s|^GW_ENV=.*|GW_ENV=$tmp/etc/orbit/hub.env|" \
    -e "s|^GW_UNIT=.*|GW_UNIT=$tmp/orbit-hub.service|" \
    -e "s|^NATS_CONF=.*|NATS_CONF=$tmp/etc/nats/nats.conf|" \
    -e "s|^NATS_AUTH=.*|NATS_AUTH=$tmp/etc/nats/nats-auth.conf|" \
    -e 's|^commit=.*|commit=$TEST_COMMIT|' -e "s|/opt/orbit-runtime/current/bin/|$RT_TEST/current/bin/|g" \
    -e "s|/proc/\$pid/exe|$tmp/exe/\$u|g" "$HERE/orbit-runtime-refresh" >"$tmp/refresh"
# As /proc/<pid>/exe, a unit's executable is a link: to its own running binary, or to systemd-executor mid-restart.
mkdir -p "$tmp/running/bin" "$tmp/exe" "$tmp/lib/systemd"
echo systemd >"$tmp/lib/systemd/systemd-executor"
for unit in nats-server orbit-hub; do ln -s "$tmp/running/bin/$unit" "$tmp/exe/$unit"; done
: >"$tmp/orbit-hub.service"
cat >"$tmp/chown" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >>"$RT_TEST/chown.log"
exit 0
SH
cat >"$tmp/incus" <<'SH'
#!/bin/sh
[ "$1" = config ] && exit 0
shift 3
exec "$@"
SH
cat >"$tmp/systemctl" <<'SH'
#!/bin/sh
case "$1" in
  is-enabled) [ "$3" != "$disabled" ] ;;
  is-active) [ "$3" != "$inactive" ] ;;
  show) echo 123 ;;
  restart)
    echo "$2" >>"$RT_TEST/restarts"
    echo "restart $2" >>"$RT_TEST/events"
    cp "$RT_TEST/current/bin/$2" "$RT_TEST/../running/bin/$2"
    ;;
  *) exit 1 ;;
esac
SH
# The refresh waits for a unit that is mid-restart: the wait is when $executor leaves systemd-executor for its binary.
cat >"$tmp/sleep" <<'SH'
#!/bin/sh
[ -n "${executor:-}" ] || exec /bin/sleep "$@"
ln -sfn "$RT_TEST/../running/bin/$executor" "$RT_TEST/../exe/$executor"
SH
chmod +x "$tmp"/{chown,incus,systemctl,sleep}
refresh() {
    : >"$RT_TEST/restarts"
    : >"$RT_TEST/events"
    : >"$RT_TEST/chown.log"
    TEST_COMMIT="$RANDOM" inactive="${2:-}" disabled="${3:-}" bash "$tmp/refresh"
    diff -u <(printf '%s' "$1") "$RT_TEST/restarts"
}
nats="$RT_TEST/cache/nats-server-v$(sed -n 's/^NATS_VERSION=//p' "$tmp/refresh")"
echo nats >"$nats"; chmod +x "$nats"
echo gateway >"$tmp/release/orbit-hub"
echo agent >"$tmp/release/orbit-agent"
refresh $'nats-server\norbit-hub\n'
echo newer >"$tmp/release/orbit-agent"
refresh ''
echo newer >"$tmp/release/orbit-hub"
refresh $'orbit-hub\n'
echo newer >"$nats"
refresh $'nats-server\n'
# A fleet seeded with the former unit is refused before anything is published.
before=$(readlink "$RT_TEST/current")
echo refused >"$tmp/release/orbit-hub"
mv "$tmp/orbit-hub.service" "$tmp/former.service"
if TEST_COMMIT=refused bash "$tmp/refresh" 2>"$RT_TEST/err"; then
    echo "FAIL: a guest without orbit-hub.service must be refused" >&2
    exit 1
fi
grep -q 'no orbit-hub.service' "$RT_TEST/err"
[ "$(readlink "$RT_TEST/current")" = "$before" ]
mv "$tmp/former.service" "$tmp/orbit-hub.service"
echo newer >"$tmp/release/orbit-hub"
for unit in nats-server orbit-hub; do
    refresh "$unit"$'\n' "$unit"
    refresh '' "$unit" "$unit"
    echo stale >"$tmp/running/bin/$unit"
    refresh "$unit"$'\n'
    # A unit read between fork and exec runs systemd-executor, not a stale binary: no second restart.
    ln -sfn "$tmp/lib/systemd/systemd-executor" "$tmp/exe/$unit"
    executor=$unit refresh ''
    [ "$tmp/exe/$unit" -ef "$tmp/running/bin/$unit" ]
done

# Broker config rendering, validation, atomic replacement, and restart ordering in orbit-runtime-refresh.
mkdir -p "$tmp/etc/orbit" "$tmp/etc/nats"
cat >"$tmp/etc/orbit/hub.env" <<ENV
ORBIT_NATS_SEED=base64:dGVzdHNlZWQ=
ORBIT_REALTIME_URL=wss://10.232.2.11:8443
ORBIT_NATS_WS_PEM=$tmp/etc/nats/ws.pem
ENV
printf 'pem-v1\n' >"$tmp/etc/nats/ws.pem"
chmod 0640 "$tmp/etc/nats/ws.pem"
cat >"$tmp/etc/nats/nats.conf" <<'CONF'
listen: 0.0.0.0:4222
jetstream {
  store_dir: "/var/lib/nats"
}
include nats-auth.conf
CONF
printf 'old-auth wss://10.232.2.11:8443\n' >"$tmp/etc/nats/nats-auth.conf"
chmod 0640 "$tmp/etc/nats/nats-auth.conf"

# Fake nats-server supporting `-t -c <temp/nats.conf>`.
cat >"$nats" <<'NATS'
#!/bin/sh
set -eu
if [ "${1:-}" = "-t" ] && [ "${2:-}" = "-c" ]; then
  cfg=$3
  dir=$(dirname "$cfg")
  grep -q '^include "nats-auth\.conf"$' "$cfg" || { echo "missing rewritten include" >&2; exit 1; }
  [ -f "$dir/nats-auth.conf" ] || { echo "missing candidate auth" >&2; exit 1; }
  echo "validate" >>"$RT_TEST/events"
  cp "$dir/nats-auth.conf" "$RT_TEST/validated-auth"
  cp "$RT_TEST/../etc/nats/nats-auth.conf" "$RT_TEST/live-during-validate"
  if grep -q "INVALID_CONFIG" "$dir/nats-auth.conf"; then
    echo "syntax error in candidate" >&2
    exit 1
  fi
  exit 0
fi
exit 0
NATS
chmod +x "$nats"

write_hub_stub() {
    local body=$1 tag=$2
    cat >"$tmp/release/orbit-hub" <<GW
#!/bin/sh
# build=$tag
if [ "\${1:-}" = "nats-config" ]; then
  [ -n "\${ORBIT_NATS_SEED:-}" ] || { echo "ORBIT_NATS_SEED unset" >&2; exit 1; }
  if [ "\${RENDER_FAIL:-0}" = 1 ]; then
    echo "simulated render failure" >&2
    exit 1
  fi
  if [ "\${RENEW_PEM:-0}" = 1 ]; then
    printf 'pem-v2\n' >"\$ORBIT_NATS_WS_PEM"
  fi
  printf '%s %s\n' "$body" "\$ORBIT_REALTIME_URL"
  exit 0
fi
exit 0
GW
    chmod +x "$tmp/release/orbit-hub"
}

# 1. Unchanged config: file is NOT rewritten (same inode), nats-server is NOT validated or restarted for config.
write_hub_stub "old-auth" "v1"
before_ino=$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")
refresh $'nats-server\norbit-hub\n'
# First run restarted nats-server because we replaced the nats binary with the validator stub;
# live auth must still be untouched (same inode) and no validation ran.
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$before_ino" ]
[ ! -e "$RT_TEST/validated-auth" ]
# Second run with only orbit-hub binary changing and still identical config: only orbit-hub restarts.
write_hub_stub "old-auth" "v2"
refresh $'orbit-hub\n'
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$before_ino" ]
diff -u <(printf 'restart orbit-hub\n') "$RT_TEST/events"

# 2. Changed config: validated against temp config before touching live file, replaced atomically keeping owner/mode,
#    and nats-server restarts BEFORE orbit-hub even though nats-server binary did not change.
want_owner=$(stat -c '%u:%g' "$tmp/etc/nats/nats-auth.conf")
write_hub_stub "SYS.ACCOUNT.ORBIT.CONNECT" "v3"
refresh $'nats-server\norbit-hub\n'
after_ino=$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")
[ "$after_ino" != "$before_ino" ]
[ "$(stat -c '%a' "$tmp/etc/nats/nats-auth.conf")" = "640" ]
grep -q "^$want_owner .*\\.nats-auth\\.conf\\." "$RT_TEST/chown.log"
diff -u <(printf 'SYS.ACCOUNT.ORBIT.CONNECT wss://10.232.2.11:8443\n') "$tmp/etc/nats/nats-auth.conf"
diff -u <(printf 'old-auth wss://10.232.2.11:8443\n') "$RT_TEST/live-during-validate"
diff -u <(printf 'SYS.ACCOUNT.ORBIT.CONNECT wss://10.232.2.11:8443\n') "$RT_TEST/validated-auth"
diff -u <(printf 'validate\nrestart nats-server\nrestart orbit-hub\n') "$RT_TEST/events"

# 3. Renewed PEM with identical auth text: validates and restarts nats-server without rewriting nats-auth.conf.
pem_ino=$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")
: >"$RT_TEST/restarts"
: >"$RT_TEST/events"
TEST_COMMIT="$RANDOM" RENEW_PEM=1 bash "$tmp/refresh"
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$pem_ino" ]
diff -u <(printf 'nats-server\n') "$RT_TEST/restarts"
diff -u <(printf 'validate\nrestart nats-server\n') "$RT_TEST/events"

# 4. Validation failure: fails clearly, leaves live file untouched, restarts neither unit.
good_ino=$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")
write_hub_stub "INVALID_CONFIG" "v4"
: >"$RT_TEST/restarts"
: >"$RT_TEST/events"
if TEST_COMMIT="$RANDOM" bash "$tmp/refresh" 2>"$RT_TEST/err"; then
    echo "FAIL: invalid config must fail refresh" >&2
    exit 1
fi
grep -q "failed validation" "$RT_TEST/err"
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$good_ino" ]
diff -u <(printf 'SYS.ACCOUNT.ORBIT.CONNECT wss://10.232.2.11:8443\n') "$tmp/etc/nats/nats-auth.conf"
[ ! -s "$RT_TEST/restarts" ]

# 5. Render failure: fails clearly, leaves live file untouched, restarts neither unit.
write_hub_stub "SYS.ACCOUNT.ORBIT.CONNECT" "v5"
: >"$RT_TEST/restarts"
: >"$RT_TEST/events"
if TEST_COMMIT="$RANDOM" RENDER_FAIL=1 bash "$tmp/refresh" 2>"$RT_TEST/err"; then
    echo "FAIL: render failure must fail refresh" >&2
    exit 1
fi
grep -q "failed to render NATS broker config" "$RT_TEST/err"
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$good_ino" ]
[ ! -s "$RT_TEST/restarts" ]

# 6. Binary without nats-config subcommand (old runtime): render skipped, file untouched, only gateway restarts.
cat >"$tmp/release/orbit-hub" <<'OLDGW'
#!/bin/sh
# legacy runtime without subcommand
exit 0
OLDGW
chmod +x "$tmp/release/orbit-hub"
refresh $'orbit-hub\n'
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$good_ino" ]
diff -u <(printf 'restart orbit-hub\n') "$RT_TEST/events"

# 7. fanout-common.sh runtime_install pushes tooling BEFORE invoking orbit-runtime-refresh.
mkdir -p "$tmp/fanout"
: >"$tmp/fanout/fanout-slots.sh"
install_calls=$(
    fn=$(sed -n '/^runtime_install() {/,/^}$/p' "$HERE/fanout-common.sh")
    [ -n "$fn" ] || { echo "runtime_install not found" >&2; exit 1; }
    NO_BUILD=0 DRY_RUN=0 FANOUT_HERE="$tmp/fanout" FANOUT_HOST=beast WORKSPACE=/srv/workspace
    RUNTIME_REFRESH=/usr/local/sbin/orbit-runtime-refresh
    say() { :; }
    die() { echo "die $*" >&2; exit 1; }
    runtime_stale_reason() { echo "stale"; }
    rust_toolchain_ensure() { :; }
    mig_slot_acquire_guarded() { :; }
    mig_slot_release() { :; }
    as_agent() { :; }
    hub_env_ensure() { echo "hub_env_ensure $1"; }
    hub_proxy_ensure() { echo "hub_proxy_ensure $1"; }
    tooling_push() { echo "tooling_push $1"; }
    cx() { echo "cx $*"; }
    hub_db_ready() { echo "hub_db_ready $1"; }
    nats_auth_ensure() { echo "nats_auth_ensure $1"; }
    eval "$fn"
    runtime_install orbit-base
)
diff -u <(printf 'hub_env_ensure orbit-base\nhub_proxy_ensure orbit-base\ntooling_push orbit-base\ncx orbit-base /usr/local/sbin/orbit-runtime-refresh\nhub_db_ready orbit-base\nnats_auth_ensure orbit-base\n') <(printf '%s\n' "$install_calls")
