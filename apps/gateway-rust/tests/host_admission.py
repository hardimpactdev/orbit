"""Run with GATEWAY_BINARY and NATS_BINARY pointing at the built fixture executables."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import uuid

from gateway_admission_fixture import exchange, gateway_fixture, launch, php, wait_ready


class HostAdmission(unittest.TestCase):
    def setUp(self):
        self.stack = stack = self.enterContext(ExitStack())
        # Generate a disposable signer. Only the worker gets the secret key.
        key, self.public_key = subprocess.check_output(["php", "-r", """
            $pair = sodium_crypto_sign_keypair();
            echo base64_encode(sodium_crypto_sign_secretkey($pair)), " ", base64_encode(sodium_crypto_sign_publickey($pair));
        """], text=True).split()
        self.worker_home = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        self.db, self.root, _, self.env = stack.enter_context(gateway_fixture(
            Path(os.environ["GATEWAY_BINARY"]).resolve(), os.environ["NATS_BINARY"],
            {"ORBIT_HOME": str(self.worker_home),
             "ORBIT_GATEWAY_RELEASE_CHECKOUT": str(self.worker_home / "current/apps/gateway"),
             "ORBIT_EXECUTOR_SIGNING_KEY": key, "ORBIT_RUST_CADDY_PHP": shutil.which("php"), "ORBIT_RUST_CADDY_PROVIDER": str(Path(__file__).with_name("host-capture.php").resolve())},
            shared_env={"ORBIT_RUST_RECEIPT_PLANS": "tool.apt_repository_remove",
                        "ORBIT_SWAMP_SSH_PUBLIC_KEY": "ssh-ed25519 " + base64.b64encode(
                            b"\0\0\0\x0bssh-ed25519\0\0\0\x20" + bytes(32)).decode()},
        ))
        # Give the private provider one read-only capture per action.
        self.worker = self.root / "worker.sock"

    def capture(self, action, **fields):
        kind = {"cli": "fleet.cli_converge", "set": "cluster.router_set", "conn_server": "fleet.conn_server_rollout"}.get(action, f"fleet.{action}")
        capture = dict(ok=True, kind=kind, target_type="fleet", target_id=1, node_id=1,
                       lock_key=kind.replace(".", "_") + ":1", input={})
        capture.update(fields)
        (self.worker_home / (action + ".json")).write_text(json.dumps(capture))

    def admit(self, action, replay=None):
        operation = {"kind": "fleet", "input": {"action": action, "node_ids": [2]}}
        if action == "conn_server":
            operation["input"].update(dry_run=True, scope="nodes", withdraw=False)
        if action == "set":
            operation = {"kind": "cluster_router", "input": {"action": "set", "cluster_id": 7, "node_id": 2}}
        request = {"caller": 1, "request_id": str(uuid.uuid4()), "operation": operation, "replay": replay}
        return exchange(self.worker, "POST", "/engine/credential-admission", request)[:2]

    def rows(self, sql, *args):
        return self.db.execute(sql, args).fetchall()

    def check_receipt_plan(self, action):
        def step(name, after):
            return dict(name=name, after=after, node_id=2, target="2", action="file.read",
                        spec={"node": 2, "action": "file.read", "input": {"path": "/etc/os-release"}, "expect": {}},
                        budget_ms=3500, resend_ms=500, optional=bool(after), success="output")
        plan = [step("verify", []), step("finish", ["verify"])]
        self.capture(action, rust_plan=plan, budget_seconds=300, cluster_id=7,
                     caddy_config=dict(gateway_checkout="/fixture", gateway_web="/fixture",
                                       gateway_home=str(self.root), websocket_port=6001))
        if action == "set":
            self.db.executescript("insert into clusters (id,name) values (7,'fixture'); update nodes set cluster_id=7 where id=2;")
        status, reply = self.admit(action)
        self.assertEqual(status, 202, reply)
        operation = reply["data"]["id"]
        rows = self.rows('select name,action,target,after,budget_ms,resend_ms,optional,success from operation_engine_steps where operation_id=? order by id', operation)
        self.assertEqual(rows, [(s["name"], "file.read", "2", json.dumps(s["after"]), 3500, 500, s["optional"], "output") for s in plan])
        state, fence = self.rows("select state,lock_key from operations where id=?", operation)[0]
        engine = json.loads(state)["engine"]
        self.assertEqual(engine["deadline_ms"] - engine["admitted_ms"], 300_000)
        self.assertEqual(engine["receipt_plan"], {"kind": reply["data"]["kind"], "fence": fence,
                                                 "steps": {s["name"]: s["spec"] for s in plan}})

        # Compare the PHP relay's actual Reverb channel and notice with the PHP broadcaster.
        frames = json.loads(php(r"""
            require "vendor/autoload.php";
            $app = require "bootstrap/app.php";
            $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
            $events = [];
            Illuminate\Support\Facades\Event::listen(App\Domain\Broadcasting\RecordBroadcast::class,
                function ($event) use (&$events) {
                    $events[] = [(string) $event->broadcastOn()[0], $event->broadcastAs(), $event->data];
                });
            $operation = App\Models\Operation::findOrFail((int) stream_get_contents(STDIN));
            $broadcast = app(App\Domain\Operations\OperationBroadcaster::class);
            $operation->sequence = 1;
            $broadcast->created($operation);
            $operation->sequence = 2;
            $broadcast->changed($operation, false);
            $stock = $events;
            $events = [];
            app(App\Infrastructure\Engine\RustFirewallNotices::class)->relay();
            echo json_encode([$stock, $events], JSON_THROW_ON_ERROR);
        """, self.env, str(operation)))
        stock, relay = frames
        self.assertEqual([(channel, event, data["sequence"]) for channel, event, data in stock],
                         [("private-orbit", "operation.created", 1),
                          (f"private-operation.{operation}", "operation.updated", 2)])
        self.assertEqual(relay, stock)

    def test_repository_remove_refuses_edited_source_with_keyless_listener(self):
        definition = {"name": "vendor", "uris": ["https://example.test"], "suites": ["stable"],
                      "components": ["main"], "signing_key": {"fingerprint": "A" * 40}}
        with self.db:
            self.db.execute("update nodes set platform='linux', user='orbit', ssh_host_key_type='ssh-ed25519', "
                            "ssh_host_key='host-key', ssh_host_fingerprint='SHA256:pinned' where id=2")
            self.db.execute("insert into node_roles (node_id, role, status) values (1,'swamp','active')")
            self.db.execute("insert into apt_repositories (id,node_id,name,definition,status) values (7,2,'vendor',?,'ready')",
                            (json.dumps(definition),))
        responder = launch(self.stack, ["php", str(Path(__file__).with_name("repository-read-fixture.php").resolve()),
                                        str(self.root), self.public_key], self.root / "reads.log",
                           self.env)
        wait_ready(responder, (self.root / "reads-ready").exists)
        status, reply, _ = exchange(self.root / "http.sock", "DELETE", "/api/v1/apt-repositories/7", None)
        self.assertEqual((status, reply.get("error", {}).get("code")), (409, "tool.repository_conflict"), reply)
        self.assertEqual(reply["error"], {"code": "tool.repository_conflict", "details": {},
                                          "message": "A managed repository path contains an unexpected file."})
        self.assertEqual(responder.wait(timeout=5), 0)
        self.assertEqual(self.rows("select status,operation_id from apt_repositories"), [("ready", None)])
        self.assertEqual(self.rows("select count(*) from operations"), [(0,)])
        self.assertEqual(self.rows("select count(*) from rust_firewall_starts"), [(0,)])

    def test_tool_manager_scope_after_capture(self):
        actions = ["install", "converge"]
        for action in actions:
            kind = f"tool.{action}"
            converge = action == "converge"
            self.capture(action, kind=kind, target_type="node_tools", node_id=2, target_id=2,
                         triggered_by="operator", swamp_workflow="operation-tool-converge",
                         lock_key="node_tools:2:" + ("converge:apt" if converge else "apt"),
                         input={"intent": {"tools": [{"manager": "apt"}]}} if converge else {"manager": "apt"})

        def admit_tool(action):
            inputs = {"action": action, "node_id": 2}
            if action == "install":
                inputs.update(manager="apt", package="test-package")
            req = {"caller": 1, "request_id": str(uuid.uuid4()), "operation": {"kind": "tool", "input": inputs}}
            return exchange(self.worker, "POST", "/engine/credential-admission", req)[:2]

        for first, second in [actions, actions[::-1]]:
            self.assertEqual(admit_tool(first)[0], 202)
            status, reply = admit_tool(second)
            self.assertEqual((status, reply.get("error", {}).get("code"), reply.get("error", {}).get("message")),
                             (409, "operation.target_busy", "Another Tool Operation owns a selected manager on this Node."))
            self.assertEqual(self.rows("select kind from operations where lock_key is not null"), [(f"tool.{first}",)])
            with self.db:
                self.db.execute("update operations set status='succeeded', lock_key=null")

        with ThreadPoolExecutor(2) as pool:
            replies = list(pool.map(admit_tool, actions))
        self.assertEqual(sorted(status for status, _ in replies), [202, 409], replies)
        self.assertEqual(next(reply["error"]["code"] for status, reply in replies if status == 409),
                         "operation.target_busy")
        self.assertEqual(self.rows("select count(*) from operations where lock_key is not null"), [(1,)])

    def test_rollback_reads_the_private_workers_release_inventory(self):
        live = "a" * 40
        inventory = self.worker_home / ".orbit/gateway-containers.json"
        inventory.parent.mkdir()
        inventory.write_text(json.dumps({"version": 2, "live": live, "old": None}))
        status, reply, _ = exchange(self.root / "http.sock", "POST",
                                    f"/api/v1/gateway/releases/{live[:12]}/rollback", {})
        self.assertEqual((status, reply["error"]["code"]), (422, "gateway.release_already_current"))
        self.assertEqual(self.rows("select count(*) from operations"), [(0,)])

    def test_peer_dns_honours_the_private_workers_peer_lock(self):
        lock = self.worker_home / "peer-configuration-locks/2.lock"
        lock.parent.mkdir()
        with lock.open("w") as stream:
            fcntl.flock(stream, fcntl.LOCK_EX)
            status, reply, _ = exchange(self.root / "http.sock", "POST", "/api/v1/fleet/nodes/2/peer-dns", {})
        self.assertEqual((status, reply["error"]["code"]), (409, "vpn.peer_dns_busy"))
        self.assertEqual(self.rows("select count(*) from operations"), [(0,)])

    def test_ssh_signer_fingerprint_is_private(self):
        status, reply, _ = exchange(self.worker, "GET", "/engine/signer-fingerprint", None)
        self.assertEqual((status, reply), (200, hashlib.sha256(base64.b64decode(self.public_key)).hexdigest()))
        status = subprocess.check_output([
            "curl", "--silent", "--show-error", "--max-time", "5", "--noproxy", "*",
            "--unix-socket", str(self.root / "http.sock"), "-H", "X-Orbit-Ingress-Peer: 10.232.0.2",
            "-o", "/dev/null", "-w", "%{http_code}", "http://127.0.0.1/engine/signer-fingerprint",
        ], text=True)
        self.assertEqual(status, "404")

    def test_release_stage_replay_aliases(self):
        self.capture("conn_server", stage_key="release-stage", stage_fingerprint="c" * 64,
                     swamp_workflow="operation-fleet-conn-server-rollout")
        first = {"key": "first", "fingerprint": "a" * 64}
        status, reply = self.admit("conn_server", first)
        self.assertEqual(status, 202, reply)
        operation = reply["data"]["id"]
        self.capture("conn_server", existing_operation_id=operation)
        second = {"key": "second", "fingerprint": "b" * 64}
        self.assertEqual(self.admit("conn_server", second)[0], 202)
        for replay in [first, second]:
            self.assertEqual(self.admit("conn_server", replay)[1]["data"]["id"], operation)
            status, reply = self.admit("conn_server", {**replay, "fingerprint": "d" * 64})
            self.assertEqual((status, reply["error"]["code"]), (409, "operation.idempotency_conflict"))
        self.assertEqual(self.rows("select key,operation_id from operation_idempotency_aliases order by key"),
                         [("first", operation), ("second", operation)])

    def test_rollout_plan(self):
        self.check_receipt_plan("rollout")

    def test_cli_plan(self):
        self.check_receipt_plan("cli")

    def test_first_router_plan(self):
        self.check_receipt_plan("set")
        self.assertEqual(self.rows("select node_id from route_publication_holds"), [(2,)])

    def test_reboot_first_delivery(self):
        self.capture("reboot", instance_plan="fleet.reboot.held.r1", budget_seconds=10800,
                     input={"intent": {"window": {"enforced": False}, "order": [2], "nodes": {"2": {
                         "node_id": 2, "name": "peer", "defer": "operator_hold", "kind": "node", "group": 1}}}})
        status, reply = self.admit("reboot")
        self.assertEqual(status, 202, reply)
        operation = reply["data"]["id"]
        with self.db:
            self.db.execute("update operations set cancel_requested_at=CURRENT_TIMESTAMP where id=?", (operation,))
        code = subprocess.check_output([
            "curl", "--silent", "--show-error", "--max-time", "10", "--noproxy", "*", "--unix-socket", str(self.worker),
            "-H", "Content-Type: application/json", "-d", json.dumps({"operation": operation, "subject": "orbit.engine.start"}),
            "-o", "/dev/null", "-w", "%{http_code}", "http://127.0.0.1/engine/event",
        ], text=True)
        self.assertEqual(code, "204")
        state = json.loads(self.rows("select state from operations where id=?", operation)[0][0])["engine"]
        self.assertEqual(state["deadline_ms"] - state["admitted_ms"], 10_800_000)
        self.assertGreaterEqual(state["started_ms"], state["admitted_ms"])
        self.assertEqual(state["instance_outcome"]["status"], "cancelled")

    def check_lease(self, action):
        self.capture(action, publication_nodes=[2, 3], swamp_workflow="operation-fleet-rollout")
        self.db.executescript("""
            insert into operations(kind,target_type,target_id,node_id,input,status,triggered_by,request_id)
            values ('node.converge','node',3,3,'{}','running','operator','fixture');
            insert into fleet_publication_leases (node_id,operation_id) values (3,last_insert_rowid());
        """)
        status, reply = self.admit(action)
        self.assertEqual(status, 409, reply)
        self.assertEqual(reply["error"]["code"], "operation.target_busy")
        self.assertEqual(reply["error"]["message"], "A Node publication is already running.")
        self.assertEqual(self.rows("select node_id from fleet_publication_leases"), [(3,)])
        self.assertEqual(self.rows("select kind from operations"), [("node.converge",)])
        self.assertEqual(self.rows("select count(*) from rust_firewall_starts"), [(0,)])
        self.db.executescript("delete from fleet_publication_leases;")
        status, reply = self.admit(action)
        self.assertEqual(status, 202, reply)
        operation = reply["data"]["id"]
        self.assertEqual(self.rows("select node_id from fleet_publication_leases where operation_id=? order by node_id", operation), [(2,), (3,)])
        self.assertEqual(self.rows("select operation_id from rust_firewall_starts"), [(operation,)])

    def test_rollout_lease(self):
        self.check_lease("rollout")

    def test_cli_lease(self):
        self.check_lease("cli")

    def test_maintenance_conflict_after_capture(self):
        for action in ["reboot", "rollout"]:
            self.capture(action, publication_nodes=[], swamp_workflow=f"operation-fleet-{action}")
        with ThreadPoolExecutor(2) as pool:
            replies = list(pool.map(self.admit, ["reboot", "rollout"]))
        self.assertEqual(sorted(status for status, _ in replies), [202, 409], replies)
        index = 0 if replies[0][0] == 409 else 1
        self.assertEqual(replies[index][1]["error"]["code"], ["fleet.reboot_waiting", "fleet.rollout_busy"][index])
        self.assertEqual(self.rows("select count(*) from operations"), [(1,)])
        self.assertEqual(self.rows("select count(*) from rust_firewall_starts"), [(1,)])


if __name__ == "__main__":
    unittest.main()
