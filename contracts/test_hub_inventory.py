"""Synthetic tests for contracts/hub_inventory.py: each builds a small repository in a temp folder, so every
refusal is proven on its own. `RealTree` reads this checkout once, without a router catalogue.

    python3 -m unittest contracts/test_hub_inventory.py
"""

import contextlib
import collections
import copy
import importlib.util
import io
import json
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("hub_inventory", HERE / "hub_inventory.py")
inv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(inv)

DOCUMENT = {"paths": {
    "/health": {"get": {"operationId": "hub-health"}},
    "/api/v1/nodes": {"get": {"operationId": "node-list"}},
    "/api/v1/nodes/{node}": {"delete": {"operationId": "node-destroy"}},
    "/api/v1/conn/me": {"get": {"operationId": "conn-me", "x-orbit-http-only": False}},
    "/api/v1/servers/{database_server}": {"get": {"operationId": "server-show"}},
}}
SOURCES = {
    "crates/hub/src/api/mod.rs": 'api.get("hub:health", "/health", h);\n',
    "crates/hub-nodes/src/api/nodes.rs": (
        'route.get("node:list", "/nodes", list);\nconst DESTROY: &str = "node:destroy";\n'
        'route.delete(DESTROY, "/nodes/{node}", destroy);\nroute.get("server:show", "/servers/{server}", show);\n'
        '#[cfg(test)]\nmod tests {\n    fn t() { route.get("fake:route", "/x", f); }\n}\n'),
    "crates/ext-conn/src/lib.rs": "use orbit_hub_shared_operations::conn_me;\napi.defined(&conn_me::OPERATION, me);\n",
    "crates/ext-probe/src/lib.rs": 'api.get("probe:ping", "/probe/ping", ping);\n',
    # One Rust test calls each documented route. The synthetic trees below change or replace these calls.
    "crates/hub/src/api/tests.rs": (
        '#[test]\nasync fn routes_answer(app: Application) {\n    app.get("/health").await;\n'
        '    call(&s, Method::GET, "/api/v1/nodes", None).await;\n'
        '    call(&s, Method::DELETE, "/api/v1/nodes/beast", None).await;\n'
        '    call(&s, Method::GET, "/api/v1/conn/me", None).await;\n'
        '    call(&s, Method::GET, "/api/v1/servers/pg", None).await;\n}\n'),
}
DATA = {
    "schema": "orbit-hub-inventory-data/1",
    "open_admission": {"hub-health": "probe"},
    "non_api": {"hub-health": "probe"},
    "test_probes": {"probe": "test only"},
    "parameter_aliases": [{"documented": "database_server", "registered": "server", "ids": ["server-show"]}],
    "fixtures": {"contracts/conn-me.json": ["conn-me"]},
    "retirement": {"old-gap": {"owner": "conn-server", "caller": "conn/caller.rs"}},
}
HISTORY = ["conn-me", "old-gap", "old-unused"] + [f"pad-{n:02}" for n in range(43)]
OPERATIONS_TXT = ("contract conn-me\nunsupported old-gap # GAP: called\nunsupported old-unused # no caller\n"
                  + "".join(f"unsupported pad-{n:02} # no caller\n" for n in range(43)))


def route(op_id, method, path, **extra):
    base = {"name": op_id.replace("-", ":"), "id": op_id, "method": method, "path": path, "tool": True,
            "extension": None, "peer": False, "audit": True, "test_only": False, "tool_input": False,
            "admission": "peer", "access": "gateway", "idempotency": None}
    base.update(extra)
    return base


CATALOGUE = {"schema": "orbit-hub-routes/1", "routes": [
    route("hub-health", "GET", "/health", tool=False, admission="open"),
    route("node-list", "GET", "/api/v1/nodes", access="collection"),
    route("node-destroy", "DELETE", "/api/v1/nodes/{node}",
          idempotency={"scope": "fixed:node.destroy", "secret_inputs": [], "streaming": False}),
    route("conn-me", "GET", "/api/v1/conn/me", extension="conn"),
    route("server-show", "GET", "/api/v1/servers/{server}"),
    route("probe-ping", "GET", "/api/v1/probe/ping", extension="probe", test_only=True),
]}


class Tree:
    """A synthetic repository with every input the inventory reads."""

    def __init__(self, directory):
        self.root = Path(directory)
        self.document = copy.deepcopy(DOCUMENT)
        self.sources = dict(SOURCES)
        self.data = copy.deepcopy(DATA)
        self.catalogue = copy.deepcopy(CATALOGUE)
        self.operations_txt = OPERATIONS_TXT
        self.history = list(HISTORY)
        self.callers = None

    def write(self):
        r = self.root
        files = {
            "docs/openapi.json": json.dumps(self.document),
            inv.DATA: json.dumps(self.data),
            "contracts/conn-me.json": "{}",
            "conn/caller.rs": "",
            "contracts/hub-shared-operations/src/conn_me.rs": 'operation_id: "conn-me",\n',
            inv.TYPESCRIPT_EXPORT: 'const ELIGIBLE = ["operation-show"];\n',
            f"{inv.API_CRATE}/operations.txt": self.operations_txt,
            inv.HISTORICAL: "# history\n" + "".join(f"{i} GET /api/v1/{i}\n" for i in sorted(self.history)),
            "catalogue.json": json.dumps(self.catalogue),
            **self.sources,
        }
        if self.callers is not None:
            files[inv.CALLERS] = self.callers
        for name, text in files.items():
            (r / name).parent.mkdir(parents=True, exist_ok=True)
            (r / name).write_text(text)

    def build(self, catalogue=True, require_callers=False):
        self.write()
        return inv.build(self.root, self.root / "docs/openapi.json",
                         self.root / "catalogue.json" if catalogue else None, require_callers)


class Inventory(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.tree = Tree(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def problems(self, **kwargs):
        return self.tree.build(**kwargs)[1]

    def test_the_synthetic_tree_joins_cleanly(self):
        inventory, problems = self.tree.build()
        self.assertEqual(problems, [])
        ops = {o["id"]: o for o in inventory["operations"]}
        self.assertEqual(ops["hub-health"]["class"], "non-api")
        self.assertEqual(ops["conn-me"]["producer"], {"crate": "ext-conn", "source": "crates/ext-conn/src/lib.rs:2",
                                                      "kind": "extension", "extension": "conn"})
        self.assertEqual(ops["conn-me"]["contract"]["owner"], "orbit:hub-shared-operations")
        self.assertEqual(ops["conn-me"]["contract"]["consumers"], ["conn-hub-api:contract"])
        self.assertEqual(ops["conn-me"]["evidence"]["fixtures"], ["contracts/conn-me.json"])
        self.assertEqual(ops["node-destroy"]["producer"]["source"], "crates/hub-nodes/src/api/nodes.rs:3")
        self.assertEqual(ops["server-show"]["registered_path"], "/api/v1/servers/{server}")
        self.assertEqual([p["id"] for p in inventory["test_probes"]], ["probe-ping"])
        c = inventory["counts"]
        self.assertEqual((c["documented"], c["registered"], c["extension"], c["http_only"], c["idempotent"],
                          c["aliased"], c["historical"], c["historical_gap"], c["callers"]),
                         (5, 5, 1, 1, 1, 1, 46, 1, None))
        self.assertEqual(inventory["callers"], "not joined")

    def test_hub_definitions_count_as_rust_but_are_not_conn_contracts(self):
        """`contracts/hub-operations` defines in Rust too; only `contracts/hub-shared-operations` is Conn's to name."""
        t = self.tree
        t.document["paths"]["/api/v1/instances/resolve"] = {"get": {"operationId": "instance-resolve",
                                                                   "x-orbit-http-only": False}}
        t.sources["crates/hub-instances/src/api/instances.rs"] = (
            "use orbit_hub_operations::instance_resolve;\napi.defined(&instance_resolve::OPERATION, resolve);\n")
        t.sources["crates/hub/src/api/resolve_tests.rs"] = (
            '#[test] async fn resolves() { app.get("/api/v1/instances/resolve?path=x").await; }\n')
        t.sources["contracts/hub-operations/src/instance_resolve.rs"] = 'operation_id: "instance-resolve",\n'
        inventory, problems = t.build(catalogue=False)
        self.assertEqual(problems, [])
        ops = {o["id"]: o for o in inventory["operations"]}
        self.assertEqual(ops["instance-resolve"]["contract"]["owner"], "orbit:hub-operations")
        self.assertEqual(ops["instance-resolve"]["producer"]["source"], "crates/hub-instances/src/api/instances.rs:2")
        self.assertEqual(ops["conn-me"]["contract"]["owner"], "orbit:hub-shared-operations")
        self.assertEqual(inventory["counts"]["defined_in_rust"], 2)
        t.operations_txt = t.operations_txt.replace("unsupported pad-00 # no caller\n", "contract instance-resolve\n")
        t.history = [h for h in t.history if h != "pad-00"] + ["instance-resolve"]
        self.assertIn("contract but not defined in contracts/hub-shared-operations/src: instance-resolve",
                      t.build(catalogue=False)[1])

    def test_static_mode_reads_no_router(self):
        inventory, problems = self.tree.build(catalogue=False)
        self.assertEqual(problems, [])
        self.assertIsNone(inventory["counts"]["registered"])

    def test_deleted_route_gives_exactly_one_failure(self):
        self.tree.catalogue["routes"] = [r for r in self.tree.catalogue["routes"] if r["id"] != "conn-me"]
        self.assertEqual(self.problems(), ["documented but not registered: GET /api/v1/conn/me (conn-me)"])

    def test_router_refusals(self):
        cases = {
            "registered twice": lambda t: t.catalogue["routes"].append(route("node-list", "GET", "/api/v1/nodes")),
            "registered but not documented": lambda t: t.catalogue["routes"].append(route("x-y", "GET", "/api/v1/x")),
            "id differs": lambda t: t.catalogue["routes"][1].update(id="node-index"),
            "test probe documented": lambda t: t.catalogue["routes"][1].update(test_only=True),
            "test-only route outside the listed probes": lambda t: t.catalogue["routes"].append(
                route("other-ping", "GET", "/api/v1/other", extension="other", test_only=True)),
            "MCP tool differs": lambda t: t.catalogue["routes"][3].update(tool=False),
            "extension differs": lambda t: t.catalogue["routes"][3].update(extension="tasks"),
            "idempotency on a read": lambda t: t.catalogue["routes"][1].update(
                idempotency={"scope": "fixed:x", "secret_inputs": [], "streaming": False}),
            "admitted without a peer but not listed": lambda t: t.catalogue["routes"][1].update(admission="open"),
            "listed as admitted without a peer but refuses one": lambda t: t.catalogue["routes"][0].update(
                admission="peer"),
            "parameter names differ without an alias": lambda t: t.catalogue["routes"][2].update(
                path="/api/v1/nodes/{name}"),
            "alias no longer needed": lambda t: t.catalogue["routes"][4].update(path="/api/v1/servers/{database_server}"),
            "listed test probe registers nothing": lambda t: t.catalogue.update(routes=t.catalogue["routes"][:-1]),
        }
        for expected, mutate in cases.items():
            with self.subTest(expected):
                self.tree = Tree(tempfile.mkdtemp(dir=self.tmp.name))
                mutate(self.tree)
                problems = self.problems()
                self.assertTrue(any(p.startswith(expected) for p in problems), problems)

    def test_an_alias_covers_only_its_listed_ids(self):
        self.tree.data["parameter_aliases"][0]["ids"] = ["node-list"]
        problems = self.problems()
        self.assertIn("parameter names differ without an alias: GET documented /api/v1/servers/{database_server}, "
                      "registered /api/v1/servers/{server} (server-show: {database_server} -> {server})", problems)
        self.assertIn("alias no longer needed: {database_server} -> {server} for node-list", problems)

    def test_source_refusals(self):
        cases = {
            "source registers no route for GET /api/v1/nodes (node-list)": lambda t: t.sources.update(
                {"crates/hub-nodes/src/api/nodes.rs": t.sources["crates/hub-nodes/src/api/nodes.rs"].replace(
                    '"node:list"', '"node:index"')}),
            "source registers node-list twice": lambda t: t.sources.update(
                {"crates/hub/src/api/extra.rs": 'route.get("node:list", "/nodes", list);\n'}),
            "source registers extra-route at crates/hub/src/api/extra.rs:1": lambda t: t.sources.update(
                {"crates/hub/src/api/extra.rs": 'route.post("extra:route", "/extra", f);\n'}),
            "source crates/ext-conn/src/lib.rs: defined operation missing": lambda t: t.sources.update(
                {"crates/ext-conn/src/lib.rs": "api.defined(&missing::OPERATION, me);\n"}),
        }
        for expected, mutate in cases.items():
            with self.subTest(expected):
                self.tree = Tree(tempfile.mkdtemp(dir=self.tmp.name))
                mutate(self.tree)
                problems = self.problems(catalogue=False)
                self.assertTrue(any(p.startswith(expected) for p in problems), problems)

    def test_inline_test_modules_register_nothing(self):
        inventory, _ = self.tree.build(catalogue=False)
        self.assertNotIn("fake-route", json.dumps(inventory))

    def test_generated_operation_after_release_is_not_historical(self):
        self.tree.operations_txt += "node-list\n"
        inventory, problems = self.tree.build()
        self.assertEqual(problems, [])
        self.assertNotIn("node-list", {h["id"] for h in inventory["historical"]})
        self.tree.operations_txt += "missing-route\n"
        self.assertTrue(any("missing-route" in p for p in self.problems()))

    def test_data_and_history_refusals(self):
        cases = {
            "non-API route not listed: hub-health": lambda t: t.data.update(non_api={}),
            "fixture missing: contracts/none.json": lambda t: t.data["fixtures"].update({"contracts/none.json": []}),
            "fixture contracts/conn-me.json names nope": lambda t: t.data["fixtures"].update(
                {"contracts/conn-me.json": ["nope"]}),
            "historical old-gap: a GAP needs a retirement owner": lambda t: t.data.update(retirement={}),
            "historical old-unused: a GAP needs a retirement owner": lambda t: t.data["retirement"].update(
                {"old-unused": {"owner": "x", "caller": "conn/caller.rs"}}),
            "historical old-gap: retirement caller conn/gone.rs does not exist": lambda t: t.data["retirement"].update(
                {"old-gap": {"owner": "x", "caller": "conn/gone.rs"}}),
            "unsupported but served: old-unused": lambda t: t.document["paths"].update(
                {"/api/v1/old": {"get": {"operationId": "old-unused"}}}),
            "contract but not served: conn-me": lambda t: t.document["paths"].pop("/api/v1/conn/me"),
            "operations.txt and conn/apps/server/crates/conn-hub-api/tests/release-2214.txt differ on pad-00":
                lambda t: t.history.remove("pad-00"),
            "operations.txt lists old-gap twice": lambda t: setattr(
                t, "operations_txt", t.operations_txt + "unsupported old-gap # GAP: again\n"),
            "operationId documented twice: node-list": lambda t: t.document["paths"].update(
                {"/api/v1/other": {"get": {"operationId": "node-list"}}}),
            "documented twice: GET /api/v1/nodes/{}": lambda t: t.document["paths"].update(
                {"/api/v1/nodes/{name}": {"get": {"operationId": "node-show"}},
                 "/api/v1/nodes/{other}": {"get": {"operationId": "node-show-2"}}}),
        }
        for expected, mutate in cases.items():
            with self.subTest(expected):
                self.tree = Tree(tempfile.mkdtemp(dir=self.tmp.name))
                mutate(self.tree)
                problems = self.problems()
                self.assertTrue(any(p.startswith(expected) for p in problems), problems)

    def test_the_historical_list_must_keep_46(self):
        self.tree.history.remove("pad-00")
        self.tree.operations_txt = self.tree.operations_txt.replace("unsupported pad-00 # no caller\n", "")
        self.assertIn(f"{inv.HISTORICAL}: release 2214 had 46 sorted unique ids, the fixture has 45 (45 unique)",
                      self.problems())

    CALLERS = (
        "BASE = dict(method='GET', client='conn-orbit', consumer='conn-orbit', scope='hub', fixture=None,\n"
        "            note=None, retirement=None, contract_owner='Orbit', problems=[])\n"
        "def call(**kw):\n"
        "    return dict(BASE, **kw)\n"
        "def validate(root, document):\n"
        "    assert {o['id'] for o in document['operations']} >= {'conn-me'}\n"
        "    assert any(h['id'] == 'old-gap' and h['gap'] for h in document['historical'])\n"
        "    return [\n"
        "        call(id='conn-me', path='/api/v1/conn/me', source='conn/x.rs:1', kind='hub-request',\n"
        "             status='supported', fixture='contracts/conn-me.json'),\n"
        "        call(id='conn-me', path='/api/v1/conn/me', source='conn/gateway.rs:9', kind='allowlist',\n"
        "             status='supported', client='conn-orbit allowlist'),\n"
        "        call(id='node-list', path='/api/v1/nodes', source='conn/gateway.rs:10', kind='allowlist',\n"
        "             status='supported', client='conn-orbit allowlist'),\n"
        "        call(id='node-destroy', path='/api/v1/nodes/{node}', source='crates/agent/src/a.rs:3',\n"
        "             kind='relative', status='supported', scope='local', client='agent', method='DELETE'),\n"
        "        call(id='old-gap', path='/api/v1/old-gap', source='conn/caller.rs:2', kind='literal',\n"
        "             status='retirement-candidate', client='conn-server',\n"
        "             retirement={'owner': 'conn-server', 'caller': 'conn/caller.rs'}),\n"
        "        call(id=None, path='/api/v1/conn/panels', source='conn/panels.rs:4', kind='hub-request',\n"
        "             status='test-only', retirement={'owner': 'Conn', 'reason': 'only its own tests call it'}),\n"
        "        call(id=None, path='/api/v1/conn/me/beacon', method='PUT', source='conn/ios/B.swift:5',\n"
        "             kind='relative', status='deferred', client='iPhone',\n"
        "             retirement={'owner': 'Conn iPhone', 'reason': 'a synthetic deferred call'}),\n"
        "    ]\n"
        "def inventory(root, document):\n"
        "    other = [dict(BASE, id=None, method=None, path=None, client='attention sender', source='conn/att.rs',\n"
        "                  kind='classified', status='inactive'),\n"
        "             dict(BASE, id=None, method=None, path=None, client='panel bridge', source='conn/bridge.rs:7',\n"
        "                  kind='literal', status='proxy-capability')]\n"
        "    return [], other, []\n")

    def test_callers_join_keeps_each_use_and_its_evidence(self):
        self.tree.callers = self.CALLERS
        inventory, problems = self.tree.build()
        self.assertEqual(problems, [])
        ops = {o["id"]: o for o in inventory["operations"]}
        shipped, arm = ops["conn-me"]["callers"]
        self.assertEqual((shipped["use"], shipped["product"], shipped["status"], shipped["scope"], shipped["fixture"],
                          shipped["kind"], shipped["contract_owner"], shipped["source"]),
                         ("shipped", "conn", "supported", "hub", "contracts/conn-me.json", "hub-request", "Orbit",
                          "conn/x.rs:1"))
        self.assertEqual(arm["use"], "declared")
        # conn-me: a shipped Conn call; node-list: only an allowlist arm; node-destroy: Orbit's agent, local scope.
        self.assertEqual((ops["conn-me"]["use"]["in_tree"], ops["conn-me"]["use"]["products"]), ("shipped", ["conn"]))
        self.assertEqual(ops["node-list"]["use"]["in_tree"], "declared")
        self.assertEqual(ops["node-list"]["use"]["declared_by"], ["conn-orbit allowlist"])
        self.assertEqual((ops["node-destroy"]["use"]["products"], ops["node-destroy"]["use"]["scopes"]),
                         (["orbit"], ["local"]))
        # No in-tree client is never "unused": the use outside the tree is named, and runtime use is not measured.
        health, server = ops["hub-health"]["use"], ops["server-show"]["use"]
        self.assertEqual((health["in_tree"], server["in_tree"]), ("none", "none"))
        self.assertEqual(health["outside_tree"], ["http without a peer: probe"])
        self.assertEqual(server["outside_tree"], ["http: a WireGuard peer the router admits (access gateway)",
                                                  "mcp: a tool on /mcp",
                                                  "panel: an api.send panel may forward it (inventory panel_bridge)"])
        self.assertIn("no live telemetry", server["runtime"])
        self.assertEqual(inventory["panel_bridge"], ["conn/bridge.rs:7"])
        # A historical GAP call keeps its owner, its caller file and operations.txt's reason.
        (gap,) = {h["id"]: h for h in inventory["historical"]}["old-gap"]["callers"]
        self.assertEqual((gap["status"], gap["use"], gap["retirement"]),
                         ("retirement-candidate", "shipped",
                          {"owner": "conn-server", "caller": "conn/caller.rs", "reason": "GAP: called"}))
        # Calls with no id keep status, owner and reason; the test-only one is not a shipped call.
        unserved = {c["path"]: c for c in inventory["unserved_calls"]}
        self.assertEqual((unserved["/api/v1/conn/panels"]["use"], unserved["/api/v1/conn/panels"]["status"]),
                         ("test-only", "test-only"))
        self.assertEqual(unserved["/api/v1/conn/me/beacon"]["retirement"]["owner"], "Conn iPhone")
        k = inventory["counts"]["callers"]
        self.assertEqual((k["shipped_ids"], k["conn_ids"], k["orbit_ids"], k["orbit_local_ids"],
                          k["declared_only_ids"], k["test_only_ids"], k["allowlist_arms"]), (2, 1, 1, 1, 1, 0, 2))
        self.assertEqual(k["unserved"], {"retirement-candidate": 1, "deferred": 1, "repair": 0, "test-only": 1})
        self.assertEqual((k["unserved_historical_gap"], k["non_calls"]),
                         (1, {"inactive": 1, "proxy-capability": 1}))
        self.assertEqual((k["no_in_tree_client_ids"], k["no_in_tree_client_mcp"]), (2, 1))
        lines = inv.summary_lines(inventory)
        self.assertIn("   callers (not measured: a static source scan; no live telemetry): 2 served ids called from "
                      "shipped code: Conn 1, Orbit's own clients 1 (1 on a nested fleet's local Hub); declared only "
                      "(a generated client or an allowlist arm, no call site) 1; test-only 0; conn-orbit allowlist arms 2",
                      lines)
        self.assertIn("   test-only GET /api/v1/conn/panels (no id): conn-orbit at conn/panels.rs:4; owner Conn", lines)
        self.assertIn("   retirement-candidate GET /api/v1/old-gap (old-gap): conn-server at conn/caller.rs:2; "
                      "owner conn-server", lines)
        self.assertTrue(any("use unknown, not disuse" in line for line in lines), lines)

    def test_callers_join_refusals(self):
        self.tree.callers = (
            "def validate(root, document):\n"
            "    call = dict(method='GET', client='conn-orbit', source='conn/x.rs:1', problems=[])\n"
            "    return [dict(call, id='old-unused', path='/api/v1/old-unused'),\n"
            "            dict(call, id='nope', path='/api/v1/nope'),\n"
            "            dict(call, id=None, path='/api/v1/new', problems=['undocumented Hub call'])]\n")
        inventory, problems = self.tree.build()
        self.assertEqual(problems, [
            "caller conn-orbit GET /api/v1/old-unused at conn/x.rs:1: calls unsupported old-unused, "
            "which operations.txt does not mark GAP",
            "caller conn-orbit GET /api/v1/nope at conn/x.rs:1: calls nope, which the inventory does not know",
            "caller conn-orbit GET /api/v1/new at conn/x.rs:1: undocumented Hub call",
        ])
        # A failing call is not counted as a use, and a module without `inventory()` has no classified non-calls.
        self.assertEqual(inventory["unserved_calls"], [])
        self.assertIsNone(inventory["classified_non_calls"])
        self.assertEqual(inventory["counts"]["callers"]["shipped_ids"], 0)

    def test_the_deleted_route_diagnostic_is_exact_with_callers_joined(self):
        self.tree.callers = self.CALLERS
        self.tree.catalogue["routes"] = [r for r in self.tree.catalogue["routes"] if r["id"] != "conn-me"]
        self.assertEqual(self.problems(require_callers=True),
                         ["documented but not registered: GET /api/v1/conn/me (conn-me)"])

    def test_missing_callers_fail_only_when_required(self):
        self.assertEqual(self.problems(), [])
        self.assertEqual(self.problems(require_callers=True), [f"callers: {inv.CALLERS} is missing"])

    def test_unreadable_input_exits_2_never_1(self):
        cases = {
            "bad catalogue schema": lambda t: t.catalogue.update(schema="other"),
            "route keys": lambda t: t.catalogue["routes"][0].pop("access"),
            "callers raise": lambda t: setattr(t, "callers", "def validate(root, document):\n    raise ValueError('x')\n"),
            "callers without validate": lambda t: setattr(t, "callers", "X = 1\n"),
            "callers return no list": lambda t: setattr(t, "callers", "def validate(root, document):\n    return 1\n"),
            "callers inventory raises": lambda t: setattr(t, "callers", "def validate(root, document):\n    return []\n"
                                                         "def inventory(root, document):\n    raise KeyError('x')\n"),
        }
        for name, mutate in cases.items():
            with self.subTest(name):
                self.tree = Tree(tempfile.mkdtemp(dir=self.tmp.name))
                mutate(self.tree)
                with self.assertRaises(inv.InputError):
                    self.tree.build()

    def test_cli_exit_codes_and_report(self):
        self.tree.write()
        root = str(self.tree.root)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(inv.main(["check", "--root", root, "--catalogue", f"{root}/catalogue.json"]), 0)
        self.assertIn("inventory: 5 documented operations over 5 paths (4 API, 1 non-API), 1 from extensions",
                      out.getvalue())
        report = Path(root) / "report.json"
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(inv.main(["report", "--root", root, "--catalogue", f"{root}/catalogue.json",
                                       "--json", str(report)]), 0)
        self.assertEqual(json.loads(report.read_text())["schema"], inv.INVENTORY_SCHEMA)
        catalogue = json.loads((Path(root) / "catalogue.json").read_text())
        catalogue["routes"] = [r for r in catalogue["routes"] if r["id"] != "conn-me"]
        (Path(root) / "catalogue.json").write_text(json.dumps(catalogue))
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(inv.main(["check", "--root", root, "--catalogue", f"{root}/catalogue.json"]), 1)
        self.assertEqual([line for line in out.getvalue().splitlines() if line.startswith("FAIL")],
                         ["FAIL documented but not registered: GET /api/v1/conn/me (conn-me)"])
        (Path(root) / "catalogue.json").write_text("{")
        err = io.StringIO()
        with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(inv.main(["check", "--root", root, "--catalogue", f"{root}/catalogue.json"]), 2)
        self.assertIn("ERROR cannot read", err.getvalue())


class RouteTests(unittest.TestCase):
    """Each documented operation needs a Rust test that sends its method and path, or an `untested_routes` reason."""

    TESTS = "crates/hub/src/api/tests.rs"
    DESTROY = '    call(&s, Method::DELETE, "/api/v1/nodes/beast", None).await;\n'
    MISSING = "no Rust test calls DELETE /api/v1/nodes/{node} (node-destroy): "

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def tree(self, sources=(), untested=None):
        """The synthetic tree without its node-destroy test, plus `sources`."""
        tree = Tree(tempfile.mkdtemp(dir=self.tmp.name))
        tree.sources[self.TESTS] = tree.sources[self.TESTS].replace(self.DESTROY, "")
        for path, text in dict(sources).items():
            tree.sources[path] = tree.sources.get(path, "") + text
        tree.data["untested_routes"] = untested or {}
        return tree

    def assert_covered(self, sources):
        inventory, problems = self.tree(sources).build(catalogue=False)
        self.assertEqual(problems, [])
        self.assertEqual(inventory["counts"]["route_tested"], inventory["counts"]["documented"])

    def assert_missing(self, sources):
        problems = self.tree(sources).build(catalogue=False)[1]
        self.assertEqual(len(problems), 1, problems)
        self.assertTrue(problems[0].startswith(self.MISSING), problems)

    def test_each_request_form_covers_its_route(self):
        forms = {
            "call": 'call(&s, Method::DELETE, "/api/v1/nodes/beast", None).await;',
            "call_raw": 'testing::call_raw(&s, Method::DELETE, "/api/v1/nodes/beast", "{").await;',
            "fluent": 's.app\n        .delete("/api/v1/nodes/beast").await;',
            "fluent request": 'app.request(Method::DELETE, "/api/v1/nodes/beast?force=1").await;',
            "builder": 'let r = Request::builder().method(Method::DELETE).header("a", "b").uri("/api/v1/nodes/beast");',
            "format!": 'call(&s, Method::DELETE, &format!("/api/v1/nodes/{name}"), None).await;',
            "format! arguments": 'call(&s, Method::DELETE, &format!("{}/{}", "/api/v1/nodes", node.name), None).await;',
            "const": 'const NODES: &str = "/api/v1/nodes";\n'
                     'let path = format!("{NODES}/{id}");\ncall(&s, Method::DELETE, &path, None).await;',
            "loop over suffixes": 'for suffix in ["", "/beast"] {\n'
                                  'call(&s, Method::DELETE, &format!("/api/v1/nodes{suffix}"), None).await;\n}',
            "loop over requests": 'let cases = [(Method::GET, "/api/v1/nodes"), (Method::DELETE, "/api/v1/nodes/beast")];\n'
                                  'for (method, path) in cases {\napp.request(method, path).await;\n}',
            "closure": 'let send = async |method: Method, path: String| { app.request(method, path).await };\n'
                       'send(Method::DELETE, format!("/api/v1/nodes/{id}")).await;',
        }
        for form, body in forms.items():
            with self.subTest(form):
                self.assert_covered({self.TESTS: f"#[test] async fn destroys(app: Application) {{\n{body}\n}}\n"})

    def test_a_helper_binds_its_parameters_at_each_call(self):
        """One level of helper: its method, its path, or a part of the path comes from the caller."""
        helpers = {
            "method and path": ('async fn send(app: &Application, method: Method, uri: &str) { app.request(method, uri).await }',
                                'send(&app, Method::DELETE, "/api/v1/nodes/beast").await;'),
            "path": ('async fn remove(s: &TestState, uri: &str) { call(s, Method::DELETE, uri, None).await }',
                     'remove(&s, &format!("/api/v1/nodes/{node}")).await;'),
            "suffix": ('async fn remove(s: &S, rest: &str) { call(s, Method::DELETE, &format!("/api/v1/{rest}"), None).await }',
                       'remove(&s, "nodes/beast").await;'),
            "path builder": ('fn node(name: &str) -> String { let n = name; format!("/api/v1/nodes/{n}") }',
                             'call(&s, Method::DELETE, &node("beast"), None).await;'),
        }
        for name, (helper, use) in helpers.items():
            with self.subTest(name):
                self.assert_covered({self.TESTS: f"{helper}\n#[test] async fn destroys() {{ {use} }}\n"})
        with self.subTest("a helper in a parent test module"):
            self.assert_covered({self.TESTS: f"mod nodes;\npub {helpers['path'][0]}\n",
                                 "crates/hub/src/api/tests/nodes.rs": f"use super::*;\n#[test] async fn t() {{ {helpers['path'][1]} }}\n"})
        with self.subTest("a helper that nothing calls"):
            self.assert_missing({self.TESTS: helpers["path"][0] + "\n"})

    def assert_tested(self, sources, expected, extra):
        """Which of the node routes `extra` adds, and node-destroy, the tests in `sources` cover."""
        tree = self.tree(sources)
        for op_id, (method, path) in extra.items():
            tree.document["paths"].setdefault(f"/api/v1{path}", {})[method] = {"operationId": op_id}
            tree.sources["crates/hub-core/src/api/extra.rs"] = tree.sources.get("crates/hub-core/src/api/extra.rs", "") + (
                f'route.{method}("{op_id.replace("-", ":")}", "{path}", handler);\n')
        inventory, _ = tree.build(catalogue=False)
        tested = {o["id"] for o in inventory["operations"] if o["evidence"]["route_test"]}
        self.assertEqual(tested & {"node-destroy", *extra}, set(expected))

    def test_a_method_is_not_the_free_helper_of_the_same_name(self):
        helper = 'async fn request(s: &TestState, path: &str) { call(s, Method::DELETE, path, None).await }\n'
        update = {"node-update": ("put", "/nodes/{node}")}
        put = 'app.request(Method::PUT, "/api/v1/nodes/beast").await;'
        test = "#[test] async fn t(app: Application) {{ {} }}\n"
        self.assert_tested({self.TESTS: helper + test.format(f'request(&s, "/api/v1/nodes").await; {put}')},
                           ["node-update"], update)
        self.assert_tested({self.TESTS: helper + test.format(f'request(&s, "/api/v1/nodes/beast").await; {put}')},
                           ["node-destroy", "node-update"], update)

    def test_a_helper_is_the_one_its_module_or_import_names(self):
        """Two modules hold a `send`: only `deletes`' sends DELETE."""
        modules = ("mod deletes {{ pub async fn send(s: &S, uri: &str) {{ call(s, Method::DELETE, uri, None).await }} }}\n"
                   "mod reads {{ pub async fn send(s: &S, uri: &str) {{ call(s, Method::GET, uri, None).await }} }}\n"
                   "mod reexports {{ pub use super::deletes::*; }}\n"
                   "{use}\n#[test] async fn t() {{ {name}(&s, \"/api/v1/nodes/beast\").await; }}\n")
        show = {"node-show": ("get", "/nodes/{node}")}
        for use, name, expected in (
                ("", "deletes::send", ["node-destroy"]), ("", "reads::send", ["node-show"]),
                ("use deletes::send;", "send", ["node-destroy"]), ("use self::reads::{send};", "send", ["node-show"]),
                ("use reads::send as read;", "read", ["node-show"]), ("use reexports::*;", "send", ["node-destroy"]),
                ("", "send", []), ("use elsewhere::send;", "send", [])):
            with self.subTest(use=use, name=name):
                self.assert_tested({self.TESTS: modules.format(use=use, name=name)}, expected, show)

    def test_a_method_helper_belongs_to_its_receivers_type(self):
        source = ("struct Fixture { app: Application }\nstruct Store { rows: Vec<i64> }\n"
                  "impl Fixture {\n    fn new() -> Self { todo!() }\n"
                  "    async fn remove(&self, uri: &str) { self.app.delete(uri).await; }\n}\n"
                  "impl Store {\n    async fn remove(&self, key: &str) { self.rows.clear(); }\n}\n"
                  "#[test] async fn t(store: &Store) {{ {} }}\n")
        source = source.replace("{{ {} }}", "{ BODY }")
        for body, expected in (('let f = Fixture::new(); f.remove("/api/v1/nodes/beast").await;', ["node-destroy"]),
                               ('store.remove("/api/v1/nodes/beast").await;', [])):
            with self.subTest(body):
                self.assert_tested({self.TESTS: source.replace("BODY", body)}, expected, {})

    def test_types_of_one_name_in_two_modules_keep_their_own_methods(self):
        """Sibling test modules each define a `Fixture` with `send`: the first sends DELETE, the second PUT."""
        update = {"node-update": ("put", "/nodes/{node}")}
        kinds = {
            "a struct": ("struct Fixture { app: Application }", "impl Fixture", "&self", "self.app", "f: &Fixture"),
            "a tuple struct": ("struct Fixture(Application);", "impl Fixture", "&self", "self.0", "f: &Fixture"),
            "a trait on the application": ("trait Fixture { async fn send(&self, uri: &str); }",
                                           "impl Fixture for Application", "&self", "self", "f: &Application"),
        }
        for kind, (item, block, receiver, app, parameter) in kinds.items():
            module = ("mod {name} {{ use super::*;\n{item}\n{block} {{\n"
                      "async fn send({receiver}, uri: &str) {{ {app}.{verb}(uri).await; }}\n}}\n"
                      "#[test] async fn t({parameter}) {{ f.send(\"{path}\").await; }}\n}}\n")
            for first, second, expected in (("/api/v1/nodes", "/api/v1/nodes/beast", ["node-update"]),
                                            ("/api/v1/nodes/beast", "/api/v1/nodes", ["node-destroy"])):
                with self.subTest(kind, expected=expected):
                    self.assert_tested({self.TESTS: "use laravel::Application;\n" + "".join(
                        module.format(name=name, verb=verb, path=path, item=item, block=block, receiver=receiver, app=app,
                                      parameter=parameter)
                        for name, verb, path in (("deletes", "delete", first), ("puts", "put", second)))}, expected, update)

    # The Hub's own import layout: its tests re-export the support crate, which re-exports the core's test state.
    SUPPORT = {
        "crates/hub-core/src/lib.rs": '#[cfg(any(test, feature = "test-fixtures"))]\npub mod testing;\n',
        "crates/hub-core/src/testing.rs": (
            "use laravel::Application;\npub struct TestState {\n    pub app: Application,\n    state: Inject<AppState>,\n}\n"
            "pub async fn state(app: &Application) -> TestState { todo!() }\n"),
        "crates/hub-test-support/src/lib.rs": "pub use orbit_hub_core::testing::*;\npub mod nodes;\n",
        "crates/hub-test-support/src/nodes.rs": (
            "use crate::TestState;\npub async fn remove(s: &TestState) { s.app.delete(\"/api/v1/nodes/beast\").await; }\n"),
        "crates/hub/src/main.rs": "mod api;\n",
        "crates/hub/src/api/mod.rs": "#[cfg(test)]\npub(crate) mod tests;\n#[cfg(test)]\nmod resource_tests;\n",
        TESTS: "pub use orbit_hub_test_support::*;\n",
    }

    def test_the_test_state_is_known_through_the_support_crates_re_exports(self):
        show = {"node-show": ("get", "/nodes/{node}")}
        test = "use crate::api::tests::state;\n#[test] async fn t(app: Application) {{\n    let s = state(&app).await;\n    {}\n}}\n"
        for body, expected in (('let hub = &s.app;\n    hub.get("/api/v1/nodes/beast").await;', ["node-show"]),
                               ('s.state.get("/api/v1/nodes/beast");', []),
                               ("orbit_hub_test_support::nodes::remove(&s).await;", ["node-destroy"])):
            with self.subTest(body):
                self.assert_tested({**self.SUPPORT, "crates/hub/src/api/resource_tests.rs": test.format(body)}, expected, show)

    def test_an_integration_test_is_its_own_crate(self):
        """Two of them share `tests/support/mod.rs`, as Cargo lays it out."""
        show = {"node-show": ("get", "/nodes/{node}")}
        test = "mod support;\nuse support::{};\n#[test] async fn t() {{ {}(&s, \"{}\").await; }}\n"
        self.assert_tested({
            "crates/hub/tests/support/mod.rs": "mod requests;\npub use requests::*;\n"
                                               "pub async fn send(s: &S, uri: &str) { call(s, Method::GET, uri, None).await; }\n",
            "crates/hub/tests/support/requests.rs": "pub async fn remove(s: &S, uri: &str) {\n"
                                                    "    call(s, Method::DELETE, uri, None).await;\n}\n",
            "crates/hub/tests/documents.rs": test.format("send", "send", "/api/v1/nodes/beast"),
            "crates/hub/tests/nodes.rs": test.format("remove", "remove", "/api/v1/nodes/beast"),
            "crates/hub/tests/wide/main.rs": "mod local;\nuse crate::local::send;\n#[test] async fn t() { send(\"/api/v1/x\"); }\n",
            "crates/hub/tests/wide/local.rs": "pub fn send(uri: &str) {}\n",
        }, ["node-destroy", "node-show"], show)

    def test_a_shared_support_module_keeps_each_crate_that_declares_it(self):
        """Two integration tests share a helper that takes its route prefix from the test crate that declares it."""
        routes = {"node-show": ("get", "/nodes/{node}"), "instance-list": ("get", "/instances"),
                  "instance-show": ("get", "/instances/{instance}"), "instance-create": ("post", "/instances")}
        crate = ('mod support;\nuse support::{{create, send}};\nconst ROOT: &str = "/api/v1/{}";\n'
                 '#[test]\nasync fn t() {{ {} }}\n')
        helpers = ('pub async fn send(s: &S, suffix: &str) { call(s, Method::GET, &format!("{ROOT}{suffix}"), None).await; }\n'
                   "pub async fn create(s: &S) { call(s, Method::POST, ROOT, None).await; }\n")
        layouts = {
            "super": {"mod.rs": "use super::ROOT;\n" + helpers},
            "crate": {"mod.rs": "use crate::ROOT;\n" + helpers},
            "a module below": {"mod.rs": "mod requests;\npub use requests::*;\n",
                               "requests.rs": "use super::super::ROOT;\n" + helpers},
        }
        for layout, files in layouts.items():
            support = {f"crates/hub/tests/support/{name}": text for name, text in files.items()}
            for nodes, instances, expected in (
                    ('send(&s, "").await;', 'send(&s, "/dev").await;', ["instance-show"]),
                    ('send(&s, "/dev").await;', 'send(&s, "").await;', ["node-show", "instance-list"]),
                    ('send(&s, "").await;', "create(&s).await;", ["instance-create"]),
                    # `create` is compiled into both crates, but only the nodes test calls it.
                    ("create(&s).await;", 'send(&s, "").await;', ["instance-list"])):
                with self.subTest(layout, nodes=nodes, instances=instances):
                    self.assert_tested({**support, "crates/hub/tests/nodes.rs": crate.format("nodes", nodes),
                                        "crates/hub/tests/instances.rs": crate.format("instances", instances)},
                                       expected, routes)

    def test_a_helper_keeps_its_route_under_a_re_exported_name(self):
        """The new name is written in neither the helper's file nor the caller's, and says nothing by itself."""
        helper = "pub async fn remove(s: &TestState) { call(s, Method::DELETE, \"/api/v1/nodes/beast\", None).await; }\n"
        layouts = {
            "one rename": {"mod.rs": "mod nodes;\npub use nodes::remove as remove_node;\n", "nodes.rs": helper},
            "a rename of a rename": {"mod.rs": "mod nodes;\nmod names;\npub use names::drop_node as remove_node;\n",
                                     "names.rs": "pub use super::nodes::{remove as drop_node};\n", "nodes.rs": helper},
            "another function's name": {"mod.rs": "mod nodes;\nmod reads;\npub use reads::list as remove_node;\n"
                                                  "pub use nodes::remove as unused;\n",
                                        "reads.rs": "pub async fn list(s: &TestState) {}\n", "nodes.rs": helper},
        }
        for layout, files in layouts.items():
            support = {f"crates/hub/tests/support/{name}": text for name, text in files.items()}
            credited = [] if layout == "another function's name" else ["node-destroy"]
            for imports, body, expected in (("", "support::remove_node(&s).await;", credited),
                                            ("use support::*;\n", "remove_node(&s).await;", credited),
                                            ("use support::remove_node as gone;\n", "gone(&s).await;", credited),
                                            ("use support::remove_node;\n", "", [])):
                with self.subTest(layout, imports=imports, body=body):
                    self.assert_tested({**support, "crates/hub/tests/nodes.rs":
                                        f"mod support;\n{imports}#[tokio::test]\nasync fn t() {{ {body} }}\n"}, expected, {})
        with self.subTest("a stale exception"):
            tree = self.tree({"crates/hub/tests/nodes.rs": "mod support;\n#[tokio::test]\n"
                                                           "async fn t() { support::remove_node(&s).await; }\n",
                              **{f"crates/hub/tests/support/{n}": text for n, text in layouts["one rename"].items()}},
                             {"node-destroy": "needs a real node"})
            self.assertEqual([p.split(" calls ")[0] for p in tree.build()[1]],
                             ["untested_routes lists node-destroy, but crates/hub/tests/nodes.rs:3"])

    def test_a_request_counts_only_when_a_test_reaches_it(self):
        remove = f"async fn remove(s: &S) {{\n{self.DESTROY}}}\n"
        for source, expected in ((remove, []), (remove + "async fn both(s: &S) { remove(s).await; }\n", []),
                                 (remove + "#[test]\nasync fn t() { remove(&s).await; }\n", ["node-destroy"]),
                                 (remove + "#[laravel::test(app = testing)]\n#[ignore]\nasync fn t() { remove(&s).await; }\n",
                                  ["node-destroy"])):
            with self.subTest(source):
                self.assert_tested({self.TESTS: source}, expected, {})

    def test_a_helpers_parameter_counts_only_as_a_call_binds_it(self):
        """A helper called only with `search` calls /nodes/search, and never /nodes/{node}."""
        reads = {"node-show": ("get", "/nodes/{node}"), "node-search": ("get", "/nodes/search")}
        bodies = {
            "in the path": 'app.get(format!("/api/v1/nodes/{tail}")).await;',
            "through a let": 'let path = format!("/api/v1/nodes/{}", tail); app.get(path).await;',
            "through a path helper": 'app.get(node(tail)).await;',
        }
        for name, body in bodies.items():
            helper = (f"async fn read(app: &Application, tail: &str) {{ {body} }}\n"
                      'fn node(name: &str) -> String { format!("/api/v1/nodes/{name}") }\n'
                      "async fn read_twice(app: &Application, last: &str) { read(app, last).await; }\n")
            for use, expected in (('read(&app, "search")', ["node-search"]), ("read(&app, &node.name)", ["node-show"]),
                                  ('read_twice(&app, "search")', ["node-search"]), ("other()", [])):
                with self.subTest(name, use=use):
                    self.assert_tested({self.TESTS: f"{helper}#[test] async fn t(app: Application) {{ {use}.await; }}\n"},
                                       expected, reads)
        with self.subTest("text made from the parameter"):
            self.assert_tested({self.TESTS: "async fn read(app: &Application, tail: &str) {\n"
                                            'app.get(format!("/api/v1/nodes/{}", tail.trim())).await;\n}\n'
                                            '#[test] async fn t(app: Application) { read(&app, "search").await; }\n'}, [], reads)

    def test_the_application_is_known_by_its_type(self):
        delete = '.delete("/api/v1/nodes/beast").await;'
        routes = {
            "a renamed parameter": f"#[test] async fn t(hub: &Application) {{ hub{delete} }}",
            "a renamed helper parameter": "async fn remove(hub: &laravel::Application, uri: &str) { hub.delete(uri).await; }\n"
                                          '#[test] async fn t() { remove(&app, "/api/v1/nodes/beast").await; }',
            "an alias": f"#[test] async fn t(app: Application) {{ let hub = &app; let again = hub.clone(); again{delete} }}",
            "an imported alias": f"use laravel::Application as Hub;\n#[test] async fn t(hub: Arc<Hub>) {{ hub{delete} }}",
            "a field": f"struct World {{ hub: Application, name: String }}\n#[test] async fn t(world: &World) {{ world.hub{delete} }}",
            "a function's result": "async fn boot() -> (Application, i64) { todo!() }\n"
                                   f"#[test] async fn t() {{ let (hub, id) = boot().await; hub{delete} }}",
        }
        for name, source in routes.items():
            with self.subTest(name):
                self.assert_tested({self.TESTS: source + "\n"}, ["node-destroy"], {})
        others = {
            "a map": f"#[test] fn t(hub: &HashMap<String, i64>) {{ hub{delete} }}",
            "a map named app": f"#[test] fn t(app: &BTreeMap<String, i64>) {{ app{delete} }}",
            "a map field": f"struct World {{ hub: Application, seen: Seen }}\n#[test] fn t(world: &World) {{ world.seen{delete} }}",
            "an undeclared name": f"#[test] fn t() {{ documented{delete} }}",
        }
        for name, source in others.items():
            with self.subTest(name):
                self.assert_tested({self.TESTS: source + "\n"}, [], {})

    def test_every_kind_of_test_code_is_read(self):
        test = f"#[test] async fn t() {{\n{self.DESTROY}}}\n"
        cases = {
            "inline module": {"crates/hub-nodes/src/api/more.rs": f"fn live() {{}}\n#[cfg(test)]\nmod tests {{\n{test}}}\n"},
            "*_tests.rs": {"crates/hub-nodes/src/api/nodes_tests.rs": test},
            "declared module": {"crates/hub-nodes/src/lib.rs": "#[cfg(test)]\nmod node_specs;\n",
                                "crates/hub-nodes/src/node_specs.rs": test},
            "integration test": {"crates/hub/tests/support/nodes.rs": test},
        }
        for name, sources in cases.items():
            with self.subTest(name):
                self.assert_covered(sources)

    def test_a_route_without_a_test_fails_with_both_ways_to_fix_it(self):
        self.assertEqual(self.tree().build()[1], [
            "no Rust test calls DELETE /api/v1/nodes/{node} (node-destroy): add a test that sends this method and path, "
            'such as call(&state, Method::DELETE, "/api/v1/nodes/{node}", ..). If the route cannot have one yet, add '
            "node-destroy with a reason to untested_routes in contracts/hub-inventory/inventory.json"])

    def test_what_is_not_a_test_request_does_not_count(self):
        call = self.DESTROY.strip()
        cases = {
            "production code": {"crates/hub-nodes/src/api/more.rs":
                                f"async fn live() {{ {call} }}\n#[cfg(test)]\nmod tests {{\n#[test] fn t() {{}}\n}}\n"
                                f"async fn later() {{ {call} }}\n"},
            "comments": {self.TESTS: f"/// {call}\n#[test] fn t() {{\n// {call}\n/* /* */ {call} */\n}}\n"},
            "a string": {self.TESTS: f"#[test] fn t() {{ let source = r#\"{call}\"#; }}\n"},
            "a path without a request": {self.TESTS: '#[test] fn t() { assert_eq!(path, "/api/v1/nodes/beast"); '
                                                     'documented.get("/api/v1/nodes/beast"); }\n'},
            "the probe of every route": {"crates/hub/src/api/tests/route_inventory_tests.rs": f"#[test] fn t() {{ {call} }}\n"},
        }
        for name, sources in cases.items():
            with self.subTest(name):
                self.assert_missing(sources)

    def test_another_method_or_path_does_not_count(self):
        cases = {
            "method": 'call(&s, Method::PUT, "/api/v1/nodes/beast", None).await;',
            "path": 'call(&s, Method::DELETE, "/api/v1/nodes/beast/doctor", None).await;',
            "a method from another row": 'for (method, path) in [(Method::DELETE, "/api/v1/nodes"), '
                                         '(Method::GET, "/api/v1/nodes/beast")] {\ncall(&s, method, path, None).await;\n}',
            "an unknown path": "call(&s, Method::DELETE, &path, None).await;",
            "an unknown tail": 'call(&s, Method::DELETE, &format!("/api/v1/nodes/{id}{tail}"), None).await;',
        }
        for name, body in cases.items():
            with self.subTest(name):
                self.assert_missing({self.TESTS: f"#[test] async fn t() {{\n{body}\n}}\n"})

    def test_a_fixed_path_is_not_the_parameter_beside_it(self):
        tree = self.tree({self.TESTS: '#[test] fn t() { call(&s, Method::DELETE, "/api/v1/nodes/whoami", None); }\n'})
        tree.document["paths"]["/api/v1/nodes/whoami"] = {"get": {"operationId": "node-whoami"}}
        tree.sources["crates/hub-nodes/src/api/whoami.rs"] = 'route.get("node:whoami", "/nodes/whoami", whoami);\n'
        problems = tree.build(catalogue=False)[1]
        self.assertEqual(sorted(p.split(": ")[0] for p in problems),
                         ["no Rust test calls DELETE /api/v1/nodes/{node} (node-destroy)",
                          "no Rust test calls GET /api/v1/nodes/whoami (node-whoami)"])

    def test_the_allowlist_holds_only_untested_documented_routes(self):
        self.assertEqual(self.tree(untested={"node-destroy": "needs a real node"}).build()[1], [])
        stale = self.tree({self.TESTS: f"#[test] fn t() {{\n{self.DESTROY}}}\n"}, {"node-destroy": "needs a real node"})
        self.assertEqual(stale.build()[1], [
            "untested_routes lists node-destroy, but crates/hub/src/api/tests.rs:9 calls DELETE /api/v1/nodes/{node}: "
            "remove the entry from contracts/hub-inventory/inventory.json"])
        problems = self.tree(untested={"node-destroy": " ", "node-gone": "retired"}).build()[1]
        self.assertEqual(problems, [
            "untested_routes lists node-gone, which is not documented: remove the entry from "
            "contracts/hub-inventory/inventory.json",
            "untested_routes lists node-destroy without a reason"])


class RealTree(unittest.TestCase):
    """This checkout, statically: the document, the registering source and the historical fixture agree."""

    @classmethod
    def setUpClass(cls):
        cls.inventory, cls.problems = inv.build(inv.ROOT, inv.ROOT / "docs/openapi.json", None, True)

    def test_the_checkout_has_no_static_problem(self):
        inventory, problems = self.inventory, self.problems
        self.assertEqual([p for p in problems if not p.startswith("caller")], [])
        c = inventory["counts"]
        # Live totals move with every new Hub operation; hold them to structure, not to numbers.
        for key in ("documented", "paths", "extension", "defined_in_rust"):
            self.assertGreater(c[key], 0, key)
        # Both contract crates define operations in Rust; Conn's contracts name only the shared crate's.
        owners = {o["contract"]["owner"] for o in inventory["operations"]}
        self.assertLessEqual({"orbit:hub-shared-operations", "orbit:hub-operations"}, owners)
        shared = set(inv.shared_definitions(inv.ROOT).values())
        for o in inventory["operations"]:
            if o["contract"]["owner"] == "orbit:hub-operations":
                self.assertNotIn(o["id"], shared, o["id"])
                self.assertNotIn("conn-hub-api:contract", o["contract"]["consumers"], o["id"])
        # Release 2214 is a frozen fixture of 46 historical ids.
        self.assertEqual(c["historical"], 46)
        gaps = sorted(h["id"] for h in inventory["historical"] if h["gap"])
        # 2D-7 removed Conn Server's thread title upload, the last caller of an unserved id.
        self.assertEqual(gaps, [])
        # 2B-7 retired Conn Server's pairing calls: still historical ids, no longer GAPs.
        historical = {h["id"] for h in inventory["historical"]}
        for retired in ("conn-pairing-create", "conn-pairing-show"):
            self.assertIn(retired, historical)
            self.assertNotIn(retired, gaps)
        # 2D-3 removed managed mode, and with it the only caller of the managed ids.
        for retired in ("conn-managed-ack", "conn-managed-authority", "conn-managed-introspect",
                        "conn-managed-realtime"):
            self.assertIn(retired, historical)
            self.assertNotIn(retired, gaps)
        self.assertIn("conn-thread-record", historical)

    def test_the_checkout_joins_its_real_callers(self):
        """The callers' real data, joined, read from source and never from traffic. The counts are held to how they
        partition the served operations, not to this tree's totals, so a new operation or caller changes no number
        here; `callers.md` (State at this tree) records the totals."""
        inventory, problems = self.inventory, self.problems
        self.assertEqual(problems, [])
        k = inventory["counts"]["callers"]
        self.assertEqual(k["test_only_ids"], 0)
        for key in ("shipped_ids", "conn_ids", "orbit_ids", "orbit_local_ids", "allowlist_arms"):
            self.assertGreater(k[key], 0, key)
        self.assertEqual(k["unserved"], {"retirement-candidate": 1, "deferred": 0, "repair": 0, "test-only": 0})
        self.assertEqual([(c["path"], c["scope"]) for c in inventory["unserved_calls"]],
                         [("/api/v1/gateway/status", "local")])
        self.assertEqual(k["unserved_historical_gap"], 0)
        self.assertIsNone(k["non_calls"].get("inactive"))
        ops = {o["id"]: o for o in inventory["operations"]}
        self.assertEqual(len(ops), inventory["counts"]["documented"])
        in_tree = collections.Counter(o["use"]["in_tree"] for o in ops.values())
        self.assertLessEqual(set(in_tree), {"shipped", "declared", "test-only", "none"})
        self.assertEqual(k["shipped_ids"], in_tree["shipped"])
        self.assertEqual(k["declared_only_ids"], in_tree["declared"])
        self.assertEqual(k["no_in_tree_client_ids"], in_tree["none"])
        # Each served id has exactly one in-tree use, so the four uses partition the documented operations.
        self.assertEqual(k["shipped_ids"] + k["declared_only_ids"] + k["test_only_ids"] + k["no_in_tree_client_ids"],
                         inventory["counts"]["documented"])
        shipped = [o for o in ops.values() if o["use"]["in_tree"] == "shipped"]
        self.assertEqual(k["conn_ids"], sum("conn" in o["use"]["products"] for o in shipped))
        self.assertEqual(k["orbit_ids"], sum("orbit" in o["use"]["products"] for o in shipped))
        self.assertLessEqual(k["orbit_local_ids"], k["orbit_ids"])
        # The Mac app's Tools installer reaches Hub's tool search, install, adopt, operation and preference routes.
        self.assertEqual(sorted(i for i, o in ops.items() if "orbit" in o["use"]["products"]),
                         ["conn-environment-register", "hub-status", "node-self-enroll", "node-show", "node-whoami",
                          "operation-show", "tool-adopt", "tool-install", "tool-list", "tool-manager-list",
                          "tool-preferences", "tool-preferences-reset", "tool-preferences-set", "tool-search"])
        self.assertEqual(sorted(i for i, o in ops.items() if "local" in o["use"]["scopes"]), ["hub-status", "node-show"])
        # Every allowlist arm's id also has a shipped call: no id counts as called on an arm alone.
        armed = {i for i, o in ops.items() if any(c["use"] == "declared" for c in o["callers"])}
        self.assertEqual(k["allowlist_arms"], sum(c["use"] == "declared" for o in ops.values() for c in o["callers"]))
        self.assertGreaterEqual(k["allowlist_arms"], len(armed))
        self.assertTrue(all(ops[i]["use"]["in_tree"] == "shipped" for i in armed))
        self.assertEqual(sorted(i for i, o in ops.items() if o["use"]["in_tree"] == "declared"),
                         ["conn-environment-unregister", "operation-cancel"])
        # 8B-1a: annotation:resolve-target has no in-tree client until Conn (8D) and Annotator (8F) call it.
        self.assertEqual(ops["annotation-resolve-target"]["use"]["in_tree"], "none")
        # 8B-2a, 8D-1a Pt2b: the canonical Hub annotation routes. 8D-1a Pt2c-i: Conn Server's orbit_link is their first
        # in-tree client, for the Orbit-managed checkout's annotations. 8D-1b Pt2: the Mac's Move to… (conn-orbit)
        # calls annotation-reassign too, on its own allowlist arm.
        for served in ("annotation-create", "annotation-list", "annotation-claim", "annotation-reassign",
                       "annotation-delete", "annotation-complete", "annotation-release", "annotation-update",
                       "annotation-screenshot-upload", "annotation-screenshot-download"):
            self.assertEqual(ops[served]["use"]["in_tree"], "shipped", served)
            expected = {"conn-server orbit_link"}
            if served == "annotation-reassign":
                expected |= {"conn-orbit", "conn-orbit allowlist"}
            self.assertEqual({c["client"] for c in ops[served]["callers"]}, expected, served)
        # A task reviewer opens the UI evidence of its checked commit through the same Conn Server client.
        for served in ("task-preview", "task-preview-image"):
            self.assertEqual({c["client"] for c in ops[served]["callers"]}, {"conn-server orbit_link"}, served)
        # 6A-4: project:update gained its first in-tree client, conn-orbit's Project icon edit; 4E-2: task:archive,
        # the Desktop tasks panel's Archive task. 5B: task:brief-review is a manual operation with no
        # in-tree client. 5A-5b: task:create gained its first in-tree client, conn-orbit's Backlog draft Save and
        # Save and start. The Desktop tasks panel's removal (Mission Control, outside this tree, holds the Tasks board
        # now) leaves its seven task actions without an in-tree client: task:update, task:start, task:complete,
        # task:cancel, task:wake, task:request-changes and task:archive.
        self.assertEqual(ops["task-brief-review"]["use"]["in_tree"], "none")
        self.assertEqual(ops["task-create"]["use"]["in_tree"], "shipped")
        # 8C-1b: task:annotator-batch:create has no in-tree client until the Annotator (8F) and the owning thread send
        # batches.
        self.assertEqual(ops["task-annotator-batch-create"]["use"]["in_tree"], "none")
        # Every served id without an in-tree client is still reachable outside the tree, and says so.
        for o in ops.values():
            if o["use"]["in_tree"] == "none":
                self.assertTrue(o["use"]["outside_tree"], o["id"])
        # 3L removed conn-orbit's test-only GET /api/v1/conn/panels helper.
        self.assertEqual([c for c in inventory["unserved_calls"] if c["path"] == "/api/v1/conn/panels"], [])
        # 2D-4 removed the iPhone's push registration: no push route and no deferred call is left.
        self.assertEqual([c for c in inventory["unserved_calls"]
                          if (c["path"] or "").startswith("/api/v1/conn/me/push")], [])
        self.assertEqual([c for c in inventory["unserved_calls"] if c["status"] == "deferred"], [])
        self.assertEqual([c for c in inventory["unserved_calls"] if "/conn/managed/" in (c["path"] or "")], [])
        self.assertEqual([c for c in inventory["unserved_calls"] if (c["path"] or "").endswith("/threads")], [])


class AiRouterModels(unittest.TestCase):
    """The hand-written operations and their shared, account-free examples."""

    @classmethod
    def setUpClass(cls):
        doc = json.loads((HERE.parent / "docs/openapi.json").read_text())
        cls.list_models = doc["paths"]["/api/v1/ai-router/models"]["get"]
        cls.components = doc["components"]
        cls.pin_model = doc["paths"]["/api/v1/ai-router/models"]["patch"]
        cls.release_model = doc["paths"]["/api/v1/ai-router/models/release"]["post"]
        cls.cases = json.loads((HERE / "ai-router-models.json").read_text())

    def test_pin_requires_explicit_model_and_uses_the_list_response(self):
        patch = self.pin_model
        self.assertEqual(patch["operationId"], "ai-router-model-pin")
        body = patch["requestBody"]["content"]["application/json"]["schema"]
        self.assertTrue(patch["requestBody"]["required"])
        self.assertEqual(set(body["required"]), {"provider", "family", "model"})
        self.assertEqual(body["properties"]["model"]["type"], ["string", "null"])
        for name in ("pin", "clear", "invalid"):
            self.assertEqual(set(self.cases[name]["request"]), set(body["required"]))
        self.assertIsNone(self.cases["clear"]["request"]["model"])
        invalid = self.cases["invalid"]
        self.assertEqual(invalid["answer"]["error"]["code"], "validation.failed")
        self.assertFalse(invalid["request"]["model"] in json.dumps(invalid["answer"]))
        release = self.release_model
        self.assertEqual(release["operationId"], "ai-router-model-release")
        released = release["requestBody"]["content"]["application/json"]["schema"]
        self.assertEqual(set(released["required"]), set(self.cases["release"]["request"]))
        self.assertEqual(released["properties"]["model"]["type"], "string")
        for operation, cases in ((self.list_models, ["list", "unavailable", "held", "withdrawn"]),
                                 (patch, ["pin", "clear", "invalid"]), (release, ["release", "invalid"])):
            for name in cases + ["forbidden", "disabled", "snapshot_unavailable"]:
                case = self.cases[name]
                response = operation["responses"][str(case["status"])]
                if "$ref" in response:
                    response = self.components["responses"][response["$ref"].split("/")[-1]]
                schema = response["content"]["application/json"]["schema"]
                expected = "AiRouterModels" if case["status"] == 200 else "ErrorResponse"
                self.assertEqual(schema["$ref"], "#/components/schemas/" + expected)
                if expected == "ErrorResponse":
                    error = case["answer"]["error"]
                    self.assertTrue(error["message"])
                    self.assertIn(error["code"], response["description"])

    def test_catalog_keeps_old_rows_and_one_effective_choice_per_family(self):
        schemas = self.components["schemas"]
        response = schemas["AiRouterModels"]["properties"]
        data = response["data"]["items"]
        self.assertEqual(set(data["required"]), {"provider", "id"})
        self.assertEqual(set(data["properties"]), {"provider", "id", "canonical_id"})
        self.assertEqual(set(schemas["AiRouterModels"]["required"]), {"data", "catalog", "released"})
        self.assertEqual(response["catalog"]["$ref"], "#/components/schemas/AiRouterModelCatalog")
        version = schemas["AiRouterCatalogModel"]["properties"]["version"]["pattern"]
        for name in ("list", "pin", "unavailable", "clear", "held", "release", "withdrawn"):
            answer = self.cases[name]["answer"]
            catalog = answer["catalog"]
            for schema, rows in (("AiRouterModelCatalog", [catalog]), ("AiRouterModelFamily", catalog["families"]),
                                 ("AiRouterCatalogModel", catalog["models"])):
                self.assertFalse(schemas[schema]["additionalProperties"])
                for row in rows:
                    self.assertLessEqual(set(schemas[schema]["required"]), row.keys())
                    self.assertLessEqual(row.keys(), schemas[schema]["properties"].keys())
            self.assertEqual(catalog["schema_version"], 1)
            self.assertGreater(catalog["revision"], 0)
            for row in answer["data"]:
                for value in row.values():
                    self.assertTrue(isinstance(value, str) and value.strip())
                self.assertLessEqual(set(data["required"]), row.keys())
                self.assertLessEqual(row.keys(), data["properties"].keys())
            families = [(f["provider"], f["family"]) for f in catalog["families"]]
            self.assertTrue(families)
            self.assertEqual(families, sorted(set(families)))
            models = {(m["provider"], m["id"]): m for m in catalog["models"]}
            self.assertEqual(len(models), len(catalog["models"]))
            self.assertEqual(list(models), sorted((r["provider"], r["id"]) for r in answer["data"]))
            effective = set()
            for family in catalog["families"]:
                provider, key = family["provider"], family["family"]
                self.assertTrue(provider and key and family["label"])
                self.assertEqual(models[provider, family["latest"]]["family"], key)
                choice = family["pin"] or answer["released"][provider][key]
                if (provider, choice) in models:
                    self.assertEqual(family["effective"], choice)
                    self.assertEqual(models[provider, choice]["family"], key)
                    effective.add((provider, choice))
                else:
                    self.assertIsNone(family["effective"])
            for key, model in models.items():
                self.assertIs(model["legacy"], key not in effective)
                if "version" in model:
                    self.assertRegex(model["version"], version)

    def test_only_the_launchable_neon_id_is_a_choice_and_helium_has_no_version(self):
        answer = self.cases["list"]["answer"]
        models = {m["id"]: m for m in answer["catalog"]["models"]}
        neon = next(r for r in answer["data"] if r["id"] == "gemini-4-neon")
        self.assertFalse(models[neon["id"]]["legacy"])
        self.assertNotIn("family", models[neon["canonical_id"]])
        self.assertEqual(models["gemini-helium"]["display_name"], "Gemini Helium")
        self.assertNotIn("version", models["gemini-helium"])

    def test_missing_pin_stops_selection_until_cleared(self):
        snapshots = [self.cases[k]["answer"]["catalog"] for k in ("pin", "unavailable", "clear")]
        self.assertLess(snapshots[0]["revision"], snapshots[1]["revision"])
        self.assertLess(snapshots[1]["revision"], snapshots[2]["revision"])
        pinned, missing, cleared = [s["families"][0] for s in snapshots]
        self.assertEqual(pinned["pin"], self.cases["pin"]["request"]["model"])
        self.assertNotEqual(pinned["pin"], pinned["latest"])
        self.assertEqual(missing["pin"], pinned["pin"])
        self.assertIsNone(missing["effective"])
        self.assertIsNone(cleared["pin"])

    def test_a_newer_model_waits_for_its_release(self):
        held, released, withdrawn = [self.cases[k]["answer"]["catalog"]["families"][0]
                                     for k in ("held", "release", "withdrawn")]
        self.assertNotEqual(held["effective"], held["latest"])
        self.assertEqual(released["effective"], self.cases["release"]["request"]["model"])
        self.assertEqual(released["effective"], held["latest"])
        self.assertIsNone(withdrawn["effective"])
        self.assertIsNotNone(withdrawn["latest"])


class CredentialGuard(unittest.TestCase):
    """Enforces Conn's `/api/send` credential-endpoint guard against `docs/openapi.json` on Linux.

    Runs in the static Hub inventory step whenever `docs/openapi.json`, `crates/*/src/**`,
    or `conn/**/*.rs` changes, so an OpenAPI change that adds a credential-shaped response fails
    on the introducing PR without fanning out to macOS GPUI builds.
    """

    GUARD_SRC = "conn/crates/conn-orbit/src/panels/bridge_guard.rs"
    GUARD_TESTS_SRC = "conn/apps/gpui/crates/conn-panel-service/src/api_send_guard_tests.rs"
    INTEGER_TOKEN_NAMES = frozenset({
        "tokens",
        "tokens_per_merged_pr",
        "inputtokens",
        "cachedinputtokens",
        "cachecreationtokens",
        "outputtokens",
        "reasoningtokens",
        "otherinputtokens",
        "otheroutputtokens",
    })
    SAFE_FIELD_NAMES = frozenset({"has_password", "credential_generation", "token_type"})
    SECRET_WORDS = ("token", "secret", "password", "credential")

    @classmethod
    def _parse_endpoints(cls, root: Path) -> list[tuple[str, str, str]]:
        import re
        text = (root / cls.GUARD_SRC).read_text()
        block = re.search(
            r"pub const HUB_CREDENTIAL_ENDPOINTS:\s*&\[HubCredentialEndpoint\]\s*=\s*&\[(.*?)\];",
            text,
            re.S,
        )
        if not block:
            raise AssertionError(f"cannot parse HUB_CREDENTIAL_ENDPOINTS in {cls.GUARD_SRC}")
        entries = []
        for entry in re.finditer(
            r'HubCredentialEndpoint\s*\{\s*operation:\s*"([^"]+)",\s*method:\s*"([^"]+)",\s*path:\s*&\[([^\]]*)\],?\s*\}',
            block.group(1),
            re.S,
        ):
            op, method, raw_segments = entry.group(1), entry.group(2), entry.group(3)
            segments = []
            for tok in re.findall(r'"([^"]+)"|\b(ANY)\b', raw_segments):
                segments.append("{}" if tok[1] == "ANY" else tok[0])
            entries.append((op, method, "/api/v1/" + "/".join(segments)))
        if not entries:
            raise AssertionError(f"parsed zero entries from HUB_CREDENTIAL_ENDPOINTS in {cls.GUARD_SRC}")
        return entries

    @classmethod
    def _parse_exemptions(cls, root: Path) -> list[tuple[str, str, str]]:
        import re
        text = (root / cls.GUARD_TESTS_SRC).read_text()
        block = re.search(
            r"const NOT_A_CREDENTIAL_SIGNALS:\s*\[[^\]]+\]\s*=\s*\[(.*?)\];",
            text,
            re.S,
        )
        if not block:
            raise AssertionError(f"cannot parse NOT_A_CREDENTIAL_SIGNALS in {cls.GUARD_TESTS_SRC}")
        exemptions = []
        for item in re.finditer(
            r'\(\s*"([^"]+)",\s*"([^"]+)",\s*"([^"]*)",\s*"[^"]*",?\s*\)',
            block.group(1),
            re.S,
        ):
            exemptions.append((item.group(1), item.group(2), item.group(3)))
        return exemptions

    @classmethod
    def _pointer(cls, doc: dict, ref: str):
        if not ref.startswith("#"):
            raise AssertionError(f"unresolved reference {ref}")
        cur = doc
        for part in ref[1:].split("/")[1:]:
            key = part.replace("~1", "/").replace("~0", "~")
            if not isinstance(cur, dict) or key not in cur:
                raise AssertionError(f"unresolved reference {ref}")
            cur = cur[key]
        return cur

    @classmethod
    def _schema_type_tag(cls, schema) -> str:
        if not isinstance(schema, dict):
            return ""
        kind = schema.get("type")
        if isinstance(kind, str):
            return kind
        if isinstance(kind, list):
            return "|".join(item for item in kind if isinstance(item, str))
        return ""

    @classmethod
    def _secret_signals(cls, openapi: dict, node, seen: set[str], out: set[tuple[str, str]]) -> None:
        if isinstance(node, dict):
            ref = node.get("$ref")
            if isinstance(ref, str) and ref not in seen:
                seen.add(ref)
                cls._secret_signals(openapi, cls._pointer(openapi, ref), seen, out)
            for key in ("properties", "headers"):
                fields = node.get(key)
                if isinstance(fields, dict):
                    for raw_name, schema in fields.items():
                        name = raw_name.lower()
                        kind = schema.get("type") if isinstance(schema, dict) else None
                        is_integer = kind == "integer" or kind == ["integer", "null"]
                        if is_integer and name in cls.INTEGER_TOKEN_NAMES:
                            continue
                        if name not in cls.SAFE_FIELD_NAMES and any(w in name for w in cls.SECRET_WORDS):
                            out.add((f"field:{name}", cls._schema_type_tag(schema)))
            for child in node.values():
                cls._secret_signals(openapi, child, seen, out)
        elif isinstance(node, list):
            for child in node:
                cls._secret_signals(openapi, child, seen, out)
        elif isinstance(node, str) and "no-store" in node.lower():
            out.add(("no-store", ""))

    @classmethod
    def _shape(cls, path: str) -> str:
        import re
        return re.sub(r"\{[^}]+\}", "{}", path)

    @classmethod
    def _evaluate(cls, openapi: dict, endpoints: list[tuple[str, str, str]],
                  exemptions: list[tuple[str, str, str]]) -> list[str]:
        problems: list[str] = []
        by_op = {op: (method, path) for op, method, path in endpoints}
        exempt_set = set(exemptions)
        all_signals: dict[str, set[tuple[str, str]]] = {}
        flagged: set[str] = set()
        for path, item in openapi.get("paths", {}).items():
            if not isinstance(item, dict):
                continue
            for method in ("get", "post", "put", "patch", "delete"):
                defn = item.get(method)
                if not isinstance(defn, dict):
                    continue
                op = defn["operationId"]
                signals: set[tuple[str, str]] = set()
                cls._secret_signals(openapi, defn.get("responses", {}), set(), signals)
                if not signals:
                    continue
                all_signals[op] = signals
                unexempted = sorted(s for s in signals if (op, s[0], s[1]) not in exempt_set)
                if not unexempted:
                    continue
                if op not in by_op:
                    problems.append(
                        f"{method.upper()} {path} ({op}) answers with unexempted credential signal(s) "
                        f"{unexempted} and is not in HUB_CREDENTIAL_ENDPOINTS"
                    )
                    continue
                listed_method, listed_path = by_op[op]
                if listed_method != method.upper():
                    problems.append(f"{op}: listed method {listed_method} != documented {method.upper()}")
                if cls._shape(listed_path) != cls._shape(path):
                    problems.append(f"{op}: listed path {listed_path} != documented {path}")
                flagged.add(op)
        stale_listed = sorted(set(by_op) - flagged)
        if stale_listed:
            problems.append(f"stale HUB_CREDENTIAL_ENDPOINTS entries: {stale_listed}")
        for op, sig, kind in exemptions:
            if (sig, kind) not in all_signals.get(op, set()):
                problems.append(f"stale NOT_A_CREDENTIAL_SIGNALS exemption: ({op}, {sig}, {kind})")
        return problems

    def test_real_tree_credential_guard_matches_openapi_and_http_only_routes(self):
        root = HERE.parent
        openapi = json.loads((root / "docs/openapi.json").read_text())
        endpoints = self._parse_endpoints(root)
        exemptions = self._parse_exemptions(root)
        self.assertEqual(self._evaluate(openapi, endpoints, exemptions), [])

        # Every listed endpoint must be registered http_only in Hub crates or published x-orbit-http-only.
        http_only: set[str] = set()
        for crate in (root / "crates").iterdir():
            src = crate / "src"
            if not src.is_dir():
                continue
            for rs in src.rglob("*.rs"):
                text = rs.read_text(errors="ignore")
                for chunk in text.split('http_only("')[1:]:
                    end = chunk.find('"')
                    if end != -1:
                        http_only.add(chunk[:end].replace(":", "-"))
        published = {
            defn["operationId"]
            for item in openapi["paths"].values() if isinstance(item, dict)
            for method in ("get", "post", "put", "patch", "delete")
            if isinstance((defn := item.get(method)), dict) and defn.get("x-orbit-http-only") is True
        }
        for op, _, _ in endpoints:
            self.assertTrue(op in http_only or op in published, f"{op} is not HTTP only")

    def test_synthetic_unlisted_secret_type_drift_and_stale_exemption_fail(self):
        base = {
            "paths": {
                "/api/v1/release-artifact-storage": {
                    "get": {
                        "operationId": "hub-release-storage-show",
                        "responses": {
                            "200": {
                                "content": {
                                    "application/json": {
                                        "schema": {
                                            "type": "object",
                                            "properties": {
                                                "credentials_configured": {"type": "boolean"},
                                            },
                                        }
                                    }
                                }
                            }
                        },
                    }
                }
            }
        }
        exemptions = [("hub-release-storage-show", "field:credentials_configured", "boolean")]
        self.assertEqual(self._evaluate(base, [], exemptions), [])

        # PR #352 replay: an unlisted endpoint with a credential field fails immediately.
        unlisted = copy.deepcopy(base)
        unlisted["paths"]["/api/v1/new-secret"] = {
            "get": {
                "operationId": "new-secret-show",
                "responses": {"200": {"properties": {"access_token": {"type": "string"}}}},
            }
        }
        self.assertTrue(any("new-secret-show" in p for p in self._evaluate(unlisted, [], exemptions)))

        # Adding a real secret field beside the exempted boolean still fails (no whole-operation bypass).
        with_secret = copy.deepcopy(base)
        props = with_secret["paths"]["/api/v1/release-artifact-storage"]["get"]["responses"]["200"][
            "content"]["application/json"]["schema"]["properties"]
        props["secret_access_key"] = {"type": "string"}
        self.assertTrue(any("field:secret_access_key" in p for p in self._evaluate(with_secret, [], exemptions)))

        # Retyping the exempted boolean to string fails immediately.
        retyped = copy.deepcopy(base)
        retyped["paths"]["/api/v1/release-artifact-storage"]["get"]["responses"]["200"][
            "content"]["application/json"]["schema"]["properties"]["credentials_configured"]["type"] = "string"
        self.assertTrue(any("hub-release-storage-show" in p for p in self._evaluate(retyped, [], exemptions)))

        # Removing the exempted field fails as a stale exemption.
        stale = copy.deepcopy(base)
        stale["paths"]["/api/v1/release-artifact-storage"]["get"]["responses"]["200"][
            "content"]["application/json"]["schema"]["properties"] = {"configured": {"type": "boolean"}}
        self.assertTrue(any("stale NOT_A_CREDENTIAL_SIGNALS" in p for p in self._evaluate(stale, [], exemptions)))

        # Unresolved $ref fails explicitly.
        broken_ref = copy.deepcopy(base)
        broken_ref["paths"]["/api/v1/release-artifact-storage"]["get"]["responses"]["400"] = {
            "$ref": "#/components/schemas/MissingError"
        }
        with self.assertRaisesRegex(AssertionError, "unresolved reference"):
            self._evaluate(broken_ref, [], exemptions)


if __name__ == "__main__":
    unittest.main()
