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
# The shared agent folder, its conversion, and which builds stay.
bash "$HERE/tests/builds.test.sh"

python3 - "$HERE/fanout-fleet.py" <<'PY'
import contextlib
import hashlib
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
    """A fake inner Hub, ready on NATS. Lists of running Operations come from `running` ({node: [operation, ...]}, empty by
    default); every other request goes to `handler`."""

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
                url = urllib.parse.urlsplit(self.path)
                status_read = url.path == "/api/v1/hub/status"
                if not status_read:
                    gateway.requests.append(rec)
                query = urllib.parse.parse_qs(url.query)
                if status_read:
                    status, payload = 200, {"data": {"database_ok": True, "nats_connected": True}}
                elif url.path == "/api/v1/operations" and query.get("status") == ["running"]:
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
              patch.object(fleet, "share_agents", return_value=({}, False)),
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
              patch.object(fleet, "share_agents", return_value=({}, False)),
              patch.object(fleet, "inspect_guest", side_effect=inspect),
              patch.object(fleet, "node", side_effect=online),
              patch.object(fleet, "wait_online", side_effect=lambda name, bound: online(name))):
            self.assertEqual(fleet.join(), 1)

    def test_switched_agent_waits_and_inactive_role_is_repaired(self):
        active = {"online": True, "roles": [{"role": "app", "status": "active"}]}
        inactive = {"online": True, "roles": [{"role": "app", "status": "failed"}]}
        with (patch.object(fleet, "NODES", {"app": {"roles": ["app"]}}),
              patch.object(fleet, "share_agents", return_value=({"app": None}, False)),
              patch.object(fleet, "settle", return_value=False), patch.object(fleet, "node", return_value=active),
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
        old_share = fleet.share_agents
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.share_agents = lambda: ({}, False)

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
            fleet.share_agents = old_share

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
        old_share = fleet.share_agents
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.share_agents = lambda: ({}, False)
        try:
            with MockHub(handle) as gw:
                with self.assertRaises(SystemExit) as ctx:
                    fleet.join()
        finally:
            fleet.NODES = old_nodes
            fleet.share_agents = old_share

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

        def fake_share():
            events.append("agent app-prod")
            return {"app-prod": None}, False

        def fake_guest(_name, *argv, check=True):
            if argv[0] == "ssh-keygen":
                return subprocess.CompletedProcess(argv, 0, "256 SHA256:testfp root@app-prod (ED25519)\n", "")
            if argv[0] == "sh":
                return subprocess.CompletedProcess(argv, 0, "", "")
            if argv[0] == "id":
                return subprocess.CompletedProcess(argv, 0, "1000\n", "")
            raise AssertionError(f"unexpected guest call: {argv}")

        saved = (fleet.NODES, fleet.guest, fleet.share_agents)
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.share_agents = fake_share
        fleet.guest = fake_guest
        try:
            with MockHub(handle):
                rc = fleet.join()
        finally:
            fleet.NODES, fleet.guest, fleet.share_agents = saved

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

        saved = (fleet.NODES, fleet.share_agents)
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.share_agents = lambda: ({}, False)
        try:
            with MockHub(handle, running={"app-prod": [{"id": "op-old", "kind": "node.add", "status": "running"}]}) as gw:
                rc = fleet.join()
        finally:
            fleet.NODES, fleet.share_agents = saved

        self.assertEqual(rc, 0)
        self.assertEqual(events, ["old running", "old failed", "role"])
        self.assertEqual([r["path"] for r in gw.requests if r["method"] == "POST"], ["/api/v1/nodes/app-prod/roles"])


GW_BIN = "a" * 64
AGENT_BIN = "b" * 64
STALE_BIN = "c" * 64
BUS_BIN = "d" * 64


class FakeGuests:
    """Answer one batched shell inspection per guest from PID and digest tables."""

    def __init__(self, pids, files):
        self.pids, self.files, self.calls, self.bus = pids, files, [], None
        self.status = {"database_ok": True, "nats_connected": True}

    def __call__(self, name, *argv, check=True, input_text=None):
        self.calls.append((name, argv))
        if argv == ("test", "-x", fleet.BUS):
            return subprocess.CompletedProcess(argv, 0 if (name, fleet.BUS) in self.files else 1, "", "")
        if argv[0] == "curl":
            data = {"bus": self.bus} if argv[-1].endswith("/realtime") else self.status
            return subprocess.CompletedProcess(argv, 22 if data is None else 0, json.dumps({"data": data}) if data else "", "")
        if argv[:3] == ("sh", "-c", fleet.INSPECT):
            unit, staged, agent, _ = argv[-4:]
            pid = self.pids.get((name, unit), "")
            values = ["v1", self.files.get((name, agent), ""), self.files.get((name, staged), ""),
                      pid, self.files.get((name, f"/proc/{pid}/exe"), "")]
            return subprocess.CompletedProcess(argv, 0, "\n".join(values) + "\n", "")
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
            if args[1] == "sh":
                barrier.wait(timeout=5)
            return guests(*args, **kwargs)

        fleet.guest = concurrent
        self.assertEqual(fleet.attest()[0], 0)
        self.assertEqual(len([argv for _, argv in guests.calls if argv[0] == "sh"]), 3)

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
                    self.assertEqual(fields[4], hashlib.sha256(binary.read_bytes()).hexdigest())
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
        self.assertCountEqual([n for n, argv in fleet.guest.calls if argv[0] == "sh"], ["gateway", "app-dev", "app-prod"])

    def with_bus(self, running=BUS_BIN):
        pids, files = healthy_guests()
        hub = fleet.HUB_GUEST
        pids[(hub, "orbit-bus.service")] = "404"
        files |= {(hub, fleet.BUS): BUS_BIN, (hub, "/proc/404/exe"): running}
        return pids, files

    def test_the_message_bus_of_a_runtime_is_attested_like_its_hub(self):
        code, evidence = self.run_attest(*self.with_bus())
        self.assertEqual((code, [(p["role"], p["unit"], p["status"]) for p in evidence["processes"]][:2]),
                         (0, [("hub", "orbit-hub.service", "ok"), ("bus", "orbit-bus.service", "ok")]))
        self.assertEqual(self.run_attest(*self.with_bus(STALE_BIN))[0], 10)
        pids, files = self.with_bus()
        pids[(fleet.HUB_GUEST, "orbit-bus.service")] = "0"
        self.assertEqual(self.run_attest(pids, files)[0], 12)

    def test_check_fails_while_the_hub_cannot_use_the_bus_of_its_runtime(self):
        usable = {"endpoints": ["quic://10.232.2.11:4470"], "root": "token=synthetic-secret"}
        states = lambda name, _: {"online": True, "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}
        for bus, want in ((usable, 0), (None, 1), ({**usable, "endpoints": []}, 1), ({**usable, "root": None}, 1)):
            fleet.guest = FakeGuests(*self.with_bus())
            fleet.guest.bus = bus
            out = io.StringIO()
            with (patch.object(fleet, "wait_online", side_effect=states), patch.object(fleet, "HUB_WAIT", 0),
                  contextlib.redirect_stdout(out)):
                self.assertEqual(fleet.check(), want, bus)
            self.assertIn("database up, message bus usable" if want == 0 else "no database or usable message bus", out.getvalue())
            self.assertNotIn("synthetic-secret", out.getvalue())
        # A runtime from before the bus is not asked for one.
        fleet.guest = FakeGuests(*healthy_guests())
        with patch.object(fleet, "wait_online", side_effect=states), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(fleet.check(), 0)
        self.assertFalse([argv for _, argv in fleet.guest.calls if argv[-1].endswith("/realtime")])

    def test_check_needs_the_database_and_what_the_runtime_runs_on(self):
        states = lambda name, _: {"online": True, "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}
        usable = {"endpoints": ["quic://10.232.2.11:4470"], "root": "synthetic root"}
        nats = {"database_ok": True, "nats_connected": True}
        # With the bus the status needs to say nothing of NATS. Without it NATS counts.
        for guests, bus, status, want in ((self.with_bus(), usable, {"database_ok": True}, 0), (self.with_bus(), usable, None, 1),
                                          (self.with_bus(), usable, {"database_ok": False}, 1), (self.with_bus(), None, nats, 1),
                                          (healthy_guests(), None, nats, 0), (healthy_guests(), None, None, 1),
                                          (healthy_guests(), None, {**nats, "database_ok": False}, 1),
                                          (healthy_guests(), None, {**nats, "nats_connected": False}, 1)):
            with self.subTest(bus=bus, status=status):
                fleet.guest = FakeGuests(*guests)
                fleet.guest.bus, fleet.guest.status = bus, status
                with (patch.object(fleet, "wait_online", side_effect=states), patch.object(fleet, "HUB_WAIT", 0),
                      contextlib.redirect_stdout(io.StringIO())):
                    self.assertEqual(fleet.check(), want)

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


class ShareTest(unittest.TestCase):
    """join and agents around `orbit-runtime-refresh agents`, whose own tests are builds.test.sh."""

    STOPPED = "2026-01-01T00:00:00.123456789Z"

    def run_mode(self, command, output="", code=0, online=True, **kwargs):
        calls, waits = [], []

        def tool(argv, **_):
            calls.append(argv)
            return subprocess.CompletedProcess(argv, code, output, "orbit-runtime-refresh: app-dev: its agent device is wrong")

        def wait(name, _bound, *, after=None):
            waits.append((name, after and after.isoformat()))
            return state if online else None

        state = {"online": True, "roles": [{"role": "app-dev", "status": "active"}]}
        with (patch.object(fleet, "NODES", {"app-dev": {"roles": ["app-dev"]}}),
              patch.object(fleet.subprocess, "run", side_effect=tool), patch.object(fleet, "node", return_value=state),
              patch.object(fleet, "settle", return_value=False), patch.object(fleet, "wait_online", side_effect=wait),
              patch.object(fleet, "add"),
              patch.object(fleet, "wait_hub", side_effect=lambda: calls.append("wait_hub")),
              patch.object(fleet, "converge", side_effect=lambda: calls.append("converge") or 0),
              patch.object(fleet, "check", side_effect=lambda *_: calls.append("check") or 0),
              contextlib.redirect_stdout(io.StringIO())):
            try:
                return command(**kwargs), calls, waits
            except SystemExit as error:
                return str(error), calls, waits

    def test_a_restarted_agent_needs_a_heartbeat_from_after_its_stop(self):
        share = [fleet.RUNTIME_REFRESH, "agents", "app-dev"]
        for command in (fleet.agents, fleet.join):
            with self.subTest(command.__name__):
                rc, calls, waits = self.run_mode(command, f"switched app-dev {self.STOPPED}\n")
                self.assertEqual((rc, calls), (0, [share, "check"]))
                self.assertEqual(waits[-1], ("app-dev", "2026-01-01T00:00:00.123456+00:00"))
                rc, calls, _ = self.run_mode(command, f"switched app-dev {self.STOPPED}\n", online=False)
                self.assertIn("app-dev: not online", str(rc))
                self.assertNotIn("check", calls)

    def test_a_conversion_ends_with_a_role_converge(self):
        for command in (fleet.agents, fleet.join):
            rc, calls, waits = self.run_mode(command, f"converted app-dev {self.STOPPED}\n")
            self.assertEqual((rc, calls[1:]), (0, ["converge"]))
            self.assertEqual(waits[-1], ("app-dev", "2026-01-01T00:00:00.123456+00:00"))

    def test_a_converted_node_needs_a_heartbeat_from_after_its_stop(self):
        # The conversion is quicker than a heartbeat: the Hub still shows the old agent online.
        roles = [{"role": "app-dev", "status": "active"}]
        old = {"online": True, "roles": roles, "last_seen": "2025-12-31T23:59:59Z"}
        new = {**old, "last_seen": "2026-01-01T00:00:01Z"}
        done = subprocess.CompletedProcess([], 0, f"converted app-dev {self.STOPPED}\n", "")
        for command in (fleet.agents, fleet.join):
            for beats in ([old], [old] * 5 + [new]):
                with (self.subTest(command=command.__name__, beats=len(beats)),
                      patch.object(fleet, "NODES", {"app-dev": {"roles": ["app-dev"]}}),
                      patch.object(fleet.subprocess, "run", return_value=done), patch.object(fleet, "settle", return_value=False),
                      patch.object(fleet, "node", side_effect=lambda _: beats.pop(0) if len(beats) > 1 else beats[0]),
                      patch.object(fleet, "ONLINE_WAIT", 0 if len(beats) == 1 else 60), patch.object(fleet.time, "sleep"),
                      patch.object(fleet, "api", side_effect=AssertionError("role work before the heartbeat")),
                      patch.object(fleet, "converge", return_value=0) as converge,
                      contextlib.redirect_stdout(io.StringIO())):
                    if len(beats) == 1:
                        with self.assertRaisesRegex(SystemExit, "app-dev: not online"):
                            command()
                        converge.assert_not_called()
                    else:
                        self.assertEqual(command(), 0)
                        self.assertEqual(beats, [new])

    def test_a_moved_nats_is_waited_for_before_the_nodes(self):
        for command in (fleet.agents, fleet.join):
            rc, calls, _ = self.run_mode(command, "moved nats-server\n")
            self.assertEqual((rc, calls[1:]), (0, ["wait_hub", "check"]))
        answers = [subprocess.CompletedProcess([], 0, body, "") for body in
                   ("", "", '{"data": {"database_ok": true, "nats_connected": false}}', "",
                    '{"data": {"database_ok": true, "nats_connected": true}}')]
        no_bus = subprocess.CompletedProcess([], 1, "", "")
        with patch.object(fleet, "guest", side_effect=[no_bus, *answers]) as guest, patch.object(fleet.time, "sleep"):
            fleet.wait_hub()
            self.assertEqual(guest.call_count, 6)
        with (patch.object(fleet, "guest", side_effect=[no_bus, *answers[:2]]), patch.object(fleet, "HUB_WAIT", 0),
              self.assertRaisesRegex(SystemExit, "no database or NATS")):
            fleet.wait_hub()

    def test_a_moved_unit_of_a_runtime_with_the_bus_waits_for_that_bus_and_not_for_nats(self):
        def hub(status, realtime):
            def guest(_, *argv, check=True):
                body = {"test": None, "curl": realtime if argv[-1].endswith("/realtime") else status}[argv[0]]
                return subprocess.CompletedProcess(argv, 0, json.dumps({"data": body}), "")
            return patch.object(fleet, "guest", side_effect=guest)

        usable = {"bus": {"endpoints": ["quic://10.232.2.11:4470"], "root": "synthetic root"}}
        with hub({"database_ok": True}, usable):
            fleet.wait_hub()
        nats = {"database_ok": True, "nats_connected": True}
        for status, realtime in ((nats, {"bus": None}), (nats, {}), ({"database_ok": False}, usable)):
            with (hub(status, realtime), patch.object(fleet, "HUB_WAIT", 0),
                  self.assertRaisesRegex(SystemExit, "no database or usable message bus")):
                fleet.wait_hub()

    def test_a_refused_mount_stops_join_and_agents(self):
        for command in (fleet.agents, fleet.join):
            error, calls, waits = self.run_mode(command, code=1)
            self.assertIn("its agent device is wrong", error)
            self.assertEqual((len(calls), waits), (1, []))

    def test_the_outer_agents_join_changes_no_mount(self):
        # An orbit-agent from before the shared mount runs this script, and writes to the guests' own folders.
        self.assertEqual(self.run_mode(fleet.join, share=False)[:2], (0, ["check"]))

    def test_online_from_before_the_restart_is_not_a_heartbeat(self):
        after = fleet.datetime.fromisoformat("2026-01-01T00:00:00Z")
        with patch.object(fleet, "node", return_value={"online": True, "last_seen": after.isoformat()}):
            self.assertIsNone(fleet.wait_online("app-dev", 0, after=after))

    def test_check_and_attest_only_read(self):
        guests = FakeGuests(*healthy_guests())
        with (patch.object(fleet, "guest", side_effect=guests),
              patch.object(fleet.subprocess, "run", side_effect=AssertionError("a command outside a guest")),
              patch.object(fleet, "wait_online", side_effect=lambda n, _: {"online": True, "roles": [
                  {"role": r, "status": "active"} for r in fleet.NODES[n]["roles"]]})):
            self.assertEqual(fleet.check(), 0)
            self.assertEqual(fleet.attest()[0], 0)
        reads = lambda argv: argv[0] == "curl" and "--request" not in argv and "--data-binary" not in argv
        self.assertTrue(all(argv[:3] == ("sh", "-c", fleet.INSPECT) or argv == ("test", "-x", fleet.BUS) or reads(argv)
                            for _, argv in guests.calls))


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
bus_restart() { echo bus_restart >>"$BOX/log"; }
wait_fleet c 120
"""
        (self.box / "log").write_text("")
        run = subprocess.run(["bash", "-c", script, "t", str(Path(sys.argv[1]).parent)], capture_output=True, text=True,
                             env={**os.environ, "FANOUT_HOST": "beast", "PROG": "t"})
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        log = (self.box / "log").read_text().splitlines()
        # The bus last: its new config needs the database that the Hub then has.
        self.assertEqual(log[-5:], ["hub_env_ensure", "hub_db_ready", "nats_auth_ensure", "hub_unit_fix", "bus_restart"])
        for name in self.guests:
            self.assertEqual(self.ran(log[:-5], name), self.CAP)


suite = unittest.TestSuite()
for case in (FleetRemoveTest, AttestTest, ShareTest, GuestDiskTest):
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
    -e "s|^CANDIDATE=.*|CANDIDATE=$tmp/candidate|" -e "s|^BUS_UNIT=.*|BUS_UNIT=$tmp/orbit-bus.service|" \
    -e "s|^RECORD=.*|RECORD=$tmp/record|" -e "s|^PENDING=.*|PENDING=$tmp/pending|" -e "s|^LOCK=.*|LOCK=$tmp/lock|" -e "s|^PROC = .*|PROC = \"$tmp/proc\"|" \
    -e "s|1000000, 1000000|$(id -u), $(id -g)|" -e "s|/proc/\$pid/exe|$tmp/proc/\$pid/exe|g" \
    -e "s|/proc/\$1/environ|$tmp/proc/\$1/environ|g" \
    "$HERE/orbit-runtime-refresh" >"$tmp/refresh"
# A unit's executable is a link: to its own running binary, or to systemd-executor mid-restart.
mkdir -p "$tmp/stale/bin" "$tmp/proc/nats-server" "$tmp/proc/orbit-hub" "$tmp/lib/systemd"
echo systemd >"$tmp/lib/systemd/systemd-executor"
exe() { ln -sfn "$2" "$tmp/proc/$1/exe"; }
for unit in nats-server orbit-hub; do echo stale >"$tmp/stale/bin/$unit"; exe "$unit" "$tmp/stale/bin/$unit"; done
: >"$tmp/orbit-hub.service"
cat >"$tmp/chown" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >>"$RT_TEST/chown.log"
exit 0
SH
cat >"$tmp/incus" <<'SH'
#!/bin/sh
[ "$1" = config ] && exit 0
[ "$1" = query ] && { echo '[{"name": "gateway", "expanded_devices": {}}]'; exit 0; }
shift 3
exec "$@"
SH
cat >"$tmp/systemctl" <<'SH'
#!/bin/sh
case "$1" in
  is-enabled) [ "$3" != "$disabled" ] ;;
  is-active) [ "$3" != "$inactive" ] ;;
  show) for unit do :; done; echo "${unit%.service}" ;;
  restart)
    echo "$2" >>"$RT_TEST/restarts"
    echo "restart $2" >>"$RT_TEST/events"
    ln -sfn "$(readlink -f "$RT_TEST/current/bin/$2")" "$RT_TEST/../proc/$2/exe"
    # As its EnvironmentFile, for the Hub: what the file holds at the start.
    [ "$2" != orbit-hub ] || [ ! -f "$RT_TEST/../etc/orbit/hub.env" ] \
      || tr '\n' '\0' <"$RT_TEST/../etc/orbit/hub.env" >"$RT_TEST/../proc/$2/environ"
    ;;
  *) exit 1 ;;
esac
SH
# The refresh waits for a unit that is mid-restart: the wait is when $executor leaves systemd-executor for its binary.
cat >"$tmp/sleep" <<'SH'
#!/bin/sh
[ -n "${executor:-}" ] || exec /bin/sleep "$@"
ln -sfn "$(readlink -f "$RT_TEST/current/bin/$executor")" "$RT_TEST/../proc/$executor/exe"
SH
chmod +x "$tmp"/{chown,incus,systemctl,sleep}
refresh() {
    : >"$RT_TEST/restarts"
    : >"$RT_TEST/events"
    : >"$RT_TEST/chown.log"
    TEST_COMMIT="$RANDOM" inactive="${2:-}" disabled="${3:-}" bash "$tmp/refresh"
    rm "$tmp/pending" # as once the publish is proved
    diff -u <(printf '%s' "$1") "$RT_TEST/restarts"
}
nats="$RT_TEST/cache/nats-server-v$(sed -n 's/^NATS_VERSION=//p' "$tmp/refresh")"
echo nats >"$nats"; chmod +x "$nats"
echo gateway >"$tmp/release/orbit-hub"
echo agent >"$tmp/release/orbit-agent"
refresh $'nats-server\norbit-hub\n'
echo newer >"$tmp/release/orbit-agent"
refresh ''
# An unchanged nats-server moves with the Hub: it never holds the previous build.
echo newer >"$tmp/release/orbit-hub"
refresh $'nats-server\norbit-hub\n'
echo newer >"$nats"
refresh $'nats-server\norbit-hub\n'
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
    exe "$unit" "$tmp/stale/bin/$unit"
    refresh "$unit"$'\n'
    # A unit read between fork and exec runs systemd-executor, not a stale binary: no second restart.
    exe "$unit" "$tmp/lib/systemd/systemd-executor"
    executor=$unit refresh ''
    [ "$tmp/proc/$unit/exe" -ef "$RT_TEST/current/bin/$unit" ]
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
# Second run with only orbit-hub binary changing and still identical config: both move to it, and nothing validates.
write_hub_stub "old-auth" "v2"
refresh $'nats-server\norbit-hub\n'
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$before_ino" ]
diff -u <(printf 'restart nats-server\nrestart orbit-hub\n') "$RT_TEST/events"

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
rm "$tmp/pending"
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

# 6. Binary without nats-config subcommand (old runtime): render skipped, file untouched, both units move.
cat >"$tmp/release/orbit-hub" <<'OLDGW'
#!/bin/sh
# legacy runtime without subcommand
exit 0
OLDGW
chmod +x "$tmp/release/orbit-hub"
refresh $'nats-server\norbit-hub\n'
[ "$(stat -c '%i' "$tmp/etc/nats/nats-auth.conf")" = "$good_ino" ]
diff -u <(printf 'restart nats-server\nrestart orbit-hub\n') "$RT_TEST/events"

# 7. fanout-common.sh runtime_install pushes tooling BEFORE invoking orbit-runtime-refresh.
mkdir -p "$tmp/fanout"
: >"$tmp/fanout/fanout-slots.sh"
publish_calls() ( # publish_calls [failing step]: runtime_install's steps in order
    broken=${1:-none}
    fn=$(sed -n '/^runtime_install() {/,/^}$/p' "$HERE/fanout-common.sh")
    [ -n "$fn" ] || { echo "runtime_install not found" >&2; exit 1; }
    fn+=$'\n'$(sed -n '/^runtime_publish() {/,/^}$/p' "$HERE/fanout-common.sh")
    NO_BUILD=0 DRY_RUN=0 FANOUT_HERE="$tmp/fanout" FANOUT_HOST=beast WORKSPACE=/srv/workspace
    RUNTIME_REFRESH=/usr/local/sbin/orbit-runtime-refresh
    say() { :; }
    die() { echo "die $*"; exit 1; }
    warn() { echo "warn $*"; }
    BUS_UNIT_SOURCE=unit
    runtime_stale_reason() { echo "stale"; }
    rust_toolchain_ensure() { :; }
    mig_slot_acquire_guarded() { :; }
    mig_slot_release() { :; }
    as_agent() { case "$3" in test) [ "${has_bus:-1}" = 1 ] ;; env | install) echo "as_agent ${*:3}" ;; esac; }
    hub_env_ensure() { echo "hub_env_ensure $1"; }
    hub_proxy_ensure() { echo "hub_proxy_ensure $1"; }
    tooling_push() { echo "tooling_push $1"; }
    cx() { echo "cx $*"; [ "${3:-}" != resume ]; }
    hub_db_ready() { echo "hub_db_ready $1"; [ "$broken" != hub_db_ready ]; }
    nats_auth_ensure() { echo "nats_auth_ensure $1"; [ "$broken" != nats_auth_ensure ]; }
    eval "$fn"
    runtime_install orbit-base
)
refresh_tool=/usr/local/sbin/orbit-runtime-refresh
steps="tooling_push orbit-base
cx orbit-base $refresh_tool resume
hub_env_ensure orbit-base
hub_proxy_ensure orbit-base
cx orbit-base $refresh_tool candidate
hub_db_ready orbit-base
nats_auth_ensure orbit-base
cx orbit-base $refresh_tool commit"
# The bus gets its config only in the commit, once the candidate Hub has its database and NATS.
diff -u <(echo "$steps") <(publish_calls | grep -v '^as_agent')
diff -u <(echo '--release -p orbit-hub -p orbit-agent -p orbit-bus
as_agent install -m 0644 unit target/release/') <(publish_calls | grep '^as_agent' | sed 's/.*\(--release\)/\1/')
# A checkout from before the bus builds and stages none.
diff -u <(echo '--release -p orbit-hub -p orbit-agent') <(has_bus=0 publish_calls | grep '^as_agent' | sed 's/.*\(--release\)/\1/')
for broken in hub_db_ready nats_auth_ensure; do
    # Whichever fails between the two, the runtime from before comes back and nothing is committed.
    if calls=$(publish_calls "$broken"); then echo "FAIL: a failed $broken must fail the publish" >&2; exit 1; fi
    diff -u <(printf '%s\n' "$broken orbit-base" "cx orbit-base $refresh_tool rollback" "die the new inner Hub's database or NATS is not ready in orbit-base") <(tail -n 3 <<<"$calls")
    ! grep -q ' commit$' <<<"$calls"
done

# The probe of the inner Hub's health. A runtime with orbit-bus is ready on a bus that the Hub can use, and one without on NATS.
health() { # health <orbit-bus: yes|no> <status data> <realtime data>: the probe's words and exit code
    local code=0
    printf '%s' "$2" >"$tmp/status"; printf '%s' "$3" >"$tmp/realtime"
    rm -f "$tmp/orbit-bus"; [ "$1" = no ] || { : >"$tmp/orbit-bus"; chmod +x "$tmp/orbit-bus"; }
    bash -c "$(FANOUT_HOST=beast PROG=t bash -c '. "$1/fanout-common.sh"; printf %s "$HUB_HEALTH_SH"' t "$HERE")" health http://hub ready "$tmp/orbit-bus" || code=$?
    echo "exit $code"
}
cat >"$tmp/curl" <<'SH'
#!/bin/sh
for url do :; done
case "$*" in *http_code*) printf 200; exit 0 ;; esac
case "$url" in */realtime) printf '{"data": %s}' "$(cat "$RT_TEST/../realtime")" ;; *) printf '{"data": %s}' "$(cat "$RT_TEST/../status")" ;; esac
SH
chmod +x "$tmp/curl"
usable='{"bus": {"endpoints": ["quic://10.232.2.11:4470"], "root": "synthetic-root"}}'
expect_health() { diff -u <(printf '%s\n' "$1" "$2") <(health "${@:3}"); }
expect_health "health 200, database_ok True, message bus usable, version v" "exit 0" yes '{"database_ok": true, "version": "v"}' "$usable"
expect_health "health 200, database_ok True, message bus not usable, version v" "exit 1" yes '{"database_ok": true, "nats_connected": true, "version": "v"}' '{"bus": null}'
expect_health "health 200, database_ok False, message bus usable, version v" "exit 1" yes '{"database_ok": false, "version": "v"}' "$usable"
expect_health "health 200, database_ok True, nats_connected True, version v" "exit 0" no '{"database_ok": true, "nats_connected": true, "version": "v"}' '{"bus": null}'
expect_health "health 200, database_ok True, nats_connected False, version v" "exit 1" no '{"database_ok": true, "nats_connected": false, "version": "v"}' "$usable"
rm "$tmp/curl"

# 8. A checkout ahead of its runtime (a task copy starts at main, its fleet at its seed's commit): the runtime is stale
# only when a runtime input changed since VERSION's commit.
stale() ( # stale: runtime_stale_reason for $seeded against the checkout in $tmp/checkout
    fn=$(sed -n '/^runtime_stale_reason() {/,/^}$/p' "$HERE/fanout-common.sh")
    [ -n "$fn" ] || { echo "runtime_stale_reason not found" >&2; exit 1; }
    eval "$(grep '^RUNTIME_SOURCES=' "$HERE/fanout-common.sh")"
    WORKSPACE="$tmp/checkout"
    runtime_commit() { echo "$seeded"; }
    runtime_lacks_bus() { [ "${lacks_bus:-0}" = 1 ]; }
    as_agent() { (cd "$2" && shift 2 && "$@"); }
    eval "$fn"
    runtime_stale_reason task-copy
)
repo() { git -C "$tmp/checkout" -c user.name=Test -c user.email=test@example.com "$@"; }
mkdir -p "$tmp/checkout/crates" "$tmp/checkout/docs"
git init -q "$tmp/checkout"
echo one >"$tmp/checkout/crates/lib.rs"
repo add . && repo commit -qm seed
seeded=$(repo rev-parse HEAD)
echo text >"$tmp/checkout/docs/page.md"
repo add . && repo commit -qm docs
[ -z "$(stale)" ]
# A Hub that could run beside the bus and does not is stale at any commit.
[ "$(lacks_bus=1 stale)" = "the runtime has no orbit-bus beside its Hub" ]
echo two >"$tmp/checkout/crates/lib.rs"
repo add . && repo commit -qm code
case "$(stale)" in "runtime built from ${seeded:0:12}, HEAD "*" changes crates contracts "*) ;; *) echo "a changed runtime input was not seen" >&2; exit 1 ;; esac
