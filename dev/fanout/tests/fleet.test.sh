#!/usr/bin/env bash
# Tests of dev/fanout/fanout-fleet.py: node:remove request bodies (offline+force, online with roles -> force,
# online without roles -> no body), operation:show polling, guard refusal handling without looping, and the running-binary
# attestation (a stale running process despite a matching symlink, MainPID 0 and other unobservable evidence).
#   bash dev/fanout/tests/fleet.test.sh
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)

# fanout-proof.sh's side of the attestation: a stale or unobservable running binary refuses the proof.
bash "$HERE/tests/proof.test.sh"

python3 - "$HERE/fanout-fleet.py" <<'PY'
import contextlib
import http.server
import io
import importlib.util
import json
import subprocess
import sys
import threading
import unittest
from unittest.mock import patch, call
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
        self._old_attest = fleet.attest
        self._old_running_binary = fleet.running_binary
        fleet.time.sleep = lambda _s: None
        fleet.POLL_INTERVAL = 0
        fleet.ONLINE_WAIT = 0
        # check() ends with the running-binary attestation; the join tests see attested processes.
        fleet.attest = lambda nodes=None: (0, {"ok": True, "failure": None, "processes": []})
        # agent_current() checks the running agent when `current` matches; these tests have no guests to ask.
        fleet.running_binary = lambda _name, _unit: {"pid": None, "digest": None, "problem": "no guests in this test"}

    def tearDown(self):
        fleet.attest = self._old_attest
        fleet.running_binary = self._old_running_binary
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

    def test_healthy_join_checks_running_work_without_repolling(self):
        def online(name):
            return {"online": True, "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}

        with (patch.object(fleet, "agent_of", return_value=("v1", "digest")) as agent,
              patch.object(fleet, "node", side_effect=online) as node,
              patch.object(fleet, "api", return_value=(200, {"data": []})) as api,
              patch.object(fleet, "wait_online", side_effect=AssertionError("duplicate poll"))):
            self.assertEqual(fleet.join(), 0)
            self.assertEqual(agent.call_args_list.count(call(fleet.GATEWAY)), 1)
            self.assertEqual(node.call_args_list, [call(name) for name in fleet.NODES])
            self.assertEqual(api.call_args_list, [
                call("GET", f"/operations?status=running&node={scope}&limit=50")
                for name in fleet.NODES for scope in (name, "*")])

    def test_switched_agent_waits_and_inactive_role_is_repaired(self):
        active = {"online": True, "roles": [{"role": "app", "status": "active"}]}
        inactive = {"online": True, "roles": [{"role": "app", "status": "failed"}]}
        with (patch.object(fleet, "NODES", {"app": {"roles": ["app"]}}),
              patch.object(fleet, "agent_of", return_value=("v1", "digest")),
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
        old_agent_of = fleet.agent_of
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n, _gateway: False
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

    @patch.object(fleet, "agent_of", return_value=("v1", "deadbeef"))
    def test_join_aborts_when_offline_remove_refused_by_guard(self, _agent_of):
        def handle(req):
            if req["method"] == "GET" and req["path"] == "/api/v1/nodes/app-prod":
                return 200, {"data": {"name": "app-prod", "online": False, "roles": [{"role": "app-prod", "status": "active"}]}}
            if req["method"] == "DELETE" and req["path"] == "/api/v1/nodes/app-prod":
                return 409, {"error": {"code": "node.has_instances", "message": "The Node still owns Instances."}}
            raise AssertionError(f"unexpected request: {req}")

        old_nodes = fleet.NODES
        old_agent_current = fleet.agent_current
        fleet.NODES = {"app-prod": {"host": "10.232.2.13", "roles": ["app-prod"]}}
        fleet.agent_current = lambda _n, _gateway: False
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

        def fake_agent_current(name, gateway):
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
        fleet.agent_current = lambda _n, _gateway: False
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
            changed = fleet.agent_current("app-dev", fleet.agent_of(fleet.GATEWAY))
        finally:
            fleet.agent_of, fleet.subprocess.run, fleet.guest = saved

        self.assertTrue(changed)
        self.assertEqual(len(guest_cmds), 1)
        cmd = guest_cmds[0][1][-1]
        self.assertIn("systemctl is-enabled -q orbit-agent.service", cmd)
        self.assertIn("systemctl restart orbit-agent.service", cmd)


GW_BIN = "a" * 64
AGENT_BIN = "b" * 64
STALE_BIN = "c" * 64


class FakeGuests:
    """Guests answering `systemctl show -p MainPID --value <unit>` and `sha256sum <path>` from tables, so the attestation
    runs offline. `pids` maps (guest, unit) to the MainPID text; `files` maps (guest, path) to a digest (absent: unreadable).
    Each guest's `current` symlink and VERSION are irrelevant on purpose: only /proc/<pid>/exe counts."""

    def __init__(self, pids, files):
        self.pids, self.files, self.calls = pids, files, []

    def __call__(self, name, *argv, check=True, input_text=None):
        self.calls.append((name, argv))
        if argv[:4] == ("systemctl", "show", "-p", "MainPID"):
            pid = self.pids.get((name, argv[-1]))
            if pid is None:
                return subprocess.CompletedProcess(argv, 1, "", f"Failed to connect to bus in {name}\n")
            return subprocess.CompletedProcess(argv, 0, f"{pid}\n", "")
        if argv[0] == "sha256sum":
            digest = self.files.get((name, argv[1]))
            if digest is None:
                return subprocess.CompletedProcess(argv, 1, "", f"sha256sum: {argv[1]}: No such file or directory\n")
            return subprocess.CompletedProcess(argv, 0, f"{digest}  {argv[1]}\n", "")
        if argv[0] == "systemctl" and argv[1] == "restart":
            return subprocess.CompletedProcess(argv, 0, "", "")
        raise AssertionError(f"unexpected guest call in {name}: {argv}")


def healthy_guests():
    pids = {("gateway", "orbit-gateway.service"): "101", ("app-dev", "orbit-agent.service"): "202",
            ("app-prod", "orbit-agent.service"): "303"}
    files = {("gateway", "/opt/orbit-runtime/current/bin/orbit-gateway"): GW_BIN,
             ("gateway", "/opt/orbit-agent/current/bin/orbit-agent"): AGENT_BIN,
             ("gateway", "/proc/101/exe"): GW_BIN, ("app-dev", "/proc/202/exe"): AGENT_BIN,
             ("app-prod", "/proc/303/exe"): AGENT_BIN}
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

    def test_every_process_running_its_staged_binary_passes(self):
        code, evidence = self.run_attest(*healthy_guests())
        self.assertEqual(code, 0)
        self.assertTrue(evidence["ok"])
        procs = self.by_guest(evidence)
        self.assertEqual(procs["gateway"]["role"], "hub")
        self.assertEqual(procs["gateway"]["unit"], "orbit-gateway.service")
        self.assertEqual(procs["gateway"]["running_sha256"], GW_BIN)
        self.assertEqual(procs["app-dev"]["role"], "technician")
        self.assertEqual(procs["app-dev"]["pid"], 202)
        self.assertEqual({p["status"] for p in evidence["processes"]}, {"ok"})
        hashed = [argv[1] for _n, argv in fleet.guest.calls if argv[0] == "sha256sum"]
        self.assertIn("/proc/101/exe", hashed)
        self.assertIn("/proc/303/exe", hashed)

    def test_stale_technician_despite_matching_symlink_fails(self):
        pids, files = healthy_guests()
        # app-prod's `current` points at the right build (agent_of would match), but the process still runs the old one.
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
        hashed = [argv[1] for n, argv in fleet.guest.calls if n == "app-dev" and argv[0] == "sha256sum"]
        self.assertEqual(hashed, [], "MainPID 0 must not hash /proc/0/exe")
        self.assertIn("infrastructure failure", "\n".join(fleet.attest_lines(evidence)))

    def test_unobservable_wins_over_stale(self):
        pids, files = healthy_guests()
        files[("app-prod", "/proc/303/exe")] = STALE_BIN
        pids[("gateway", "orbit-gateway.service")] = "0"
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
        saved = (fleet.wait_online, fleet.agent_of)
        fleet.wait_online = lambda name, _b: {"name": name, "online": True,
                                              "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}
        fleet.agent_of = lambda _n: ("v1", AGENT_BIN)
        fleet.guest = FakeGuests(pids, files)
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                rc = fleet.check()
        finally:
            fleet.wait_online, fleet.agent_of = saved
        self.assertEqual(rc, 1)
        self.assertIn("ok    app-dev", out.getvalue())
        self.assertIn("FAIL  app-dev   orbit-agent.service", out.getvalue())

    def test_check_fails_when_the_staged_agent_differs_from_the_gateways(self):
        saved = (fleet.wait_online, fleet.agent_of, fleet.attest)
        fleet.wait_online = lambda name, _b: {"name": name, "online": True,
                                              "roles": [{"role": r, "status": "active"} for r in fleet.NODES[name]["roles"]]}
        fleet.agent_of = lambda n: ("v2", AGENT_BIN) if n == "gateway" else ("v1", STALE_BIN)
        fleet.attest = lambda nodes=None: (0, {"ok": True, "failure": None, "processes": []})
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                rc = fleet.check()
        finally:
            fleet.wait_online, fleet.agent_of, fleet.attest = saved
        self.assertEqual(rc, 1)
        self.assertIn("FAIL  app-dev", out.getvalue())

    def test_agent_current_restarts_a_stale_running_agent_when_current_matches(self):
        pids, files = healthy_guests()
        files[("app-dev", "/proc/202/exe")] = STALE_BIN
        saved = fleet.agent_of
        fleet.agent_of = lambda _n: ("v1", AGENT_BIN)
        fleet.guest = FakeGuests(pids, files)
        try:
            changed = fleet.agent_current("app-dev", ("v1", AGENT_BIN))
        finally:
            fleet.agent_of = saved
        self.assertTrue(changed)
        self.assertIn(("app-dev", ("systemctl", "restart", "orbit-agent.service")), fleet.guest.calls)

    def test_agent_current_leaves_a_matching_running_agent_alone(self):
        saved = fleet.agent_of
        fleet.agent_of = lambda _n: ("v1", AGENT_BIN)
        fleet.guest = FakeGuests(*healthy_guests())
        try:
            changed = fleet.agent_current("app-dev", ("v1", AGENT_BIN))
        finally:
            fleet.agent_of = saved
        self.assertFalse(changed)
        self.assertFalse([c for c in fleet.guest.calls if c[1][:2] == ("systemctl", "restart")])


suite = unittest.TestSuite()
for case in (FleetRemoveTest, AttestTest):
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
    -e 's|^commit=.*|commit=$TEST_COMMIT|' -e "s|/opt/orbit-runtime/current/bin/|$RT_TEST/current/bin/|g" \
    -e "s|/proc/\$pid/exe|$tmp/running/\$u|g" "$HERE/orbit-runtime-refresh" >"$tmp/refresh"
mkdir "$tmp/running"
printf '#!/bin/sh\nexit 0\n' >"$tmp/chown"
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
  restart) echo "$2" >>"$RT_TEST/restarts"; cp "$RT_TEST/current/bin/$2" "$RT_TEST/../running/$2" ;;
  *) exit 1 ;;
esac
SH
chmod +x "$tmp"/{chown,incus,systemctl}
refresh() {
    : >"$RT_TEST/restarts"
    TEST_COMMIT="$RANDOM" inactive="${2:-}" disabled="${3:-}" bash "$tmp/refresh"
    diff -u <(printf '%s' "$1") "$RT_TEST/restarts"
}
nats="$RT_TEST/cache/nats-server-v$(sed -n 's/^NATS_VERSION=//p' "$tmp/refresh")"
echo nats >"$nats"; chmod +x "$nats"
echo gateway >"$tmp/release/orbit-gateway"
echo agent >"$tmp/release/orbit-agent"
refresh $'nats-server\norbit-gateway\n'
echo newer >"$tmp/release/orbit-agent"
refresh ''
echo newer >"$tmp/release/orbit-gateway"
refresh $'orbit-gateway\n'
echo newer >"$nats"
refresh $'nats-server\n'
for unit in nats-server orbit-gateway; do
    refresh "$unit"$'\n' "$unit"
    refresh '' "$unit" "$unit"
    echo stale >"$tmp/running/$unit"
    refresh "$unit"$'\n'
done
