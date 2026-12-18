"""Synthetic tests for contracts/gateway_inventory.py: each builds a small repository in a temp folder, so every
refusal is proven on its own. `RealTree` reads this checkout once, without a router catalogue.

    python3 -m unittest contracts/test_gateway_inventory.py
"""

import contextlib
import copy
import importlib.util
import io
import json
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("gateway_inventory", HERE / "gateway_inventory.py")
inv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(inv)

DOCUMENT = {"paths": {
    "/health": {"get": {"operationId": "gateway-health"}},
    "/api/v1/nodes": {"get": {"operationId": "node-list"}},
    "/api/v1/nodes/{node}": {"delete": {"operationId": "node-destroy"}},
    "/api/v1/conn/me": {"get": {"operationId": "conn-me", "x-orbit-http-only": False}},
    "/api/v1/servers/{database_server}": {"get": {"operationId": "server-show"}},
}}
SOURCES = {
    "crates/gateway/src/api/mod.rs": 'api.get("gateway:health", "/health", h);\n',
    "crates/gateway-nodes/src/api/nodes.rs": (
        'route.get("node:list", "/nodes", list);\nconst DESTROY: &str = "node:destroy";\n'
        'route.delete(DESTROY, "/nodes/{node}", destroy);\nroute.get("server:show", "/servers/{server}", show);\n'
        '#[cfg(test)]\nmod tests {\n    fn t() { route.get("fake:route", "/x", f); }\n}\n'),
    "crates/ext-conn/src/lib.rs": "use orbit_gateway_operations::conn_me;\napi.defined(&conn_me::OPERATION, me);\n",
    "crates/ext-probe/src/lib.rs": 'api.get("probe:ping", "/probe/ping", ping);\n',
}
DATA = {
    "schema": "orbit-gateway-inventory-data/1",
    "open_admission": {"gateway-health": "probe"},
    "non_api": {"gateway-health": "probe"},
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


CATALOGUE = {"schema": "orbit-gateway-routes/1", "routes": [
    route("gateway-health", "GET", "/health", tool=False, admission="open"),
    route("node-list", "GET", "/api/v1/nodes", access="collection"),
    route("node-destroy", "DELETE", "/api/v1/nodes/{node}",
          idempotency={"scope": "fixed:node.destroy", "secret_inputs": [], "streaming": False}),
    route("conn-me", "GET", "/api/v1/conn/me", extension="conn"),
    route("server-show", "GET", "/api/v1/servers/{server}"),
    route("probe-ping", "GET", "/api/v1/probe/ping", extension="probe", test_only=True),
]}


def fake_swamp(root, ops, problems):
    return {"declared": {o["id"]: "swamp/proof/x.cases.yaml" for o in ops},
            "exercised": {o["id"]: ["swamp/proof/x.cases.yaml"] for o in ops}}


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
            "contracts/gateway-operations/src/conn_me.rs": 'operation_id: "conn-me",\n',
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
                         self.root / "catalogue.json" if catalogue else None, require_callers, swamp=fake_swamp)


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
        self.assertEqual(ops["gateway-health"]["class"], "non-api")
        self.assertEqual(ops["conn-me"]["producer"], {"crate": "ext-conn", "source": "crates/ext-conn/src/lib.rs:2",
                                                      "kind": "extension", "extension": "conn"})
        self.assertEqual(ops["conn-me"]["contract"]["owner"], "orbit:gateway-operations")
        self.assertEqual(ops["conn-me"]["contract"]["consumers"], ["conn-gateway-api:contract"])
        self.assertEqual(ops["conn-me"]["evidence"]["fixtures"], ["contracts/conn-me.json"])
        self.assertEqual(ops["node-destroy"]["producer"]["source"], "crates/gateway-nodes/src/api/nodes.rs:3")
        self.assertEqual(ops["server-show"]["registered_path"], "/api/v1/servers/{server}")
        self.assertEqual([p["id"] for p in inventory["test_probes"]], ["probe-ping"])
        c = inventory["counts"]
        self.assertEqual((c["documented"], c["registered"], c["extension"], c["http_only"], c["idempotent"],
                          c["aliased"], c["historical"], c["historical_gap"], c["callers"]),
                         (5, 5, 1, 1, 1, 1, 46, 1, None))
        self.assertEqual(inventory["callers"], "not joined")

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
                {"crates/gateway-nodes/src/api/nodes.rs": t.sources["crates/gateway-nodes/src/api/nodes.rs"].replace(
                    '"node:list"', '"node:index"')}),
            "source registers node-list twice": lambda t: t.sources.update(
                {"crates/gateway/src/api/extra.rs": 'route.get("node:list", "/nodes", list);\n'}),
            "source registers extra-route at crates/gateway/src/api/extra.rs:1": lambda t: t.sources.update(
                {"crates/gateway/src/api/extra.rs": 'route.post("extra:route", "/extra", f);\n'}),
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

    def test_data_and_history_refusals(self):
        cases = {
            "non-API route not listed: gateway-health": lambda t: t.data.update(non_api={}),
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
            "operations.txt and conn/apps/server/crates/conn-gateway-api/tests/release-2214.txt differ on pad-00":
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
        "        call(id='conn-me', path='/api/v1/conn/me', source='conn/x.rs:1', kind='gateway-request',\n"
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
        "        call(id=None, path='/api/v1/conn/panels', source='conn/panels.rs:4', kind='gateway-request',\n"
        "             status='test-only', retirement={'owner': 'Conn', 'reason': 'only its own tests call it'}),\n"
        "        call(id=None, path='/api/v1/conn/me/push-device', method='PUT', source='conn/ios/P.swift:5',\n"
        "             kind='relative', status='deferred', client='iPhone',\n"
        "             retirement={'owner': 'Conn iPhone', 'reason': 'kept for the push phase'}),\n"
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
                         ("shipped", "conn", "supported", "hub", "contracts/conn-me.json", "gateway-request", "Orbit",
                          "conn/x.rs:1"))
        self.assertEqual(arm["use"], "declared")
        # conn-me: a shipped Conn call; node-list: only an allowlist arm; node-destroy: Orbit's agent, local scope.
        self.assertEqual((ops["conn-me"]["use"]["in_tree"], ops["conn-me"]["use"]["products"]), ("shipped", ["conn"]))
        self.assertEqual(ops["node-list"]["use"]["in_tree"], "declared")
        self.assertEqual(ops["node-list"]["use"]["declared_by"], ["conn-orbit allowlist"])
        self.assertEqual((ops["node-destroy"]["use"]["products"], ops["node-destroy"]["use"]["scopes"]),
                         (["orbit"], ["local"]))
        # No in-tree client is never "unused": the use outside the tree is named, and runtime use is not measured.
        health, server = ops["gateway-health"]["use"], ops["server-show"]["use"]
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
        self.assertEqual(unserved["/api/v1/conn/me/push-device"]["retirement"]["owner"], "Conn iPhone")
        k = inventory["counts"]["callers"]
        self.assertEqual((k["shipped_ids"], k["conn_ids"], k["orbit_ids"], k["orbit_local_ids"],
                          k["declared_only_ids"], k["test_only_ids"], k["allowlist_arms"]), (2, 1, 1, 1, 1, 0, 2))
        self.assertEqual(k["unserved"], {"retirement-candidate": 1, "deferred": 1, "repair": 0, "test-only": 1})
        self.assertEqual((k["unserved_historical_gap"], k["non_calls"]),
                         (1, {"inactive": 1, "proxy-capability": 1}))
        self.assertEqual((k["no_in_tree_client_ids"], k["no_in_tree_client_mcp"]), (2, 1))
        lines = inv.summary_lines(inventory)
        self.assertIn("   callers (not measured: a static source scan; no live telemetry): 2 served ids called from "
                      "shipped code: Conn 1, Orbit's own clients 1 (1 on a nested fleet's local Gateway); declared only "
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
            "            dict(call, id=None, path='/api/v1/new', problems=['undocumented Gateway call'])]\n")
        inventory, problems = self.tree.build()
        self.assertEqual(problems, [
            "caller conn-orbit GET /api/v1/old-unused at conn/x.rs:1: calls unsupported old-unused, "
            "which operations.txt does not mark GAP",
            "caller conn-orbit GET /api/v1/nope at conn/x.rs:1: calls nope, which the inventory does not know",
            "caller conn-orbit GET /api/v1/new at conn/x.rs:1: undocumented Gateway call",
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
        build = inv.build
        inv.build = lambda *a: build(*a, swamp=fake_swamp)
        try:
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
        finally:
            inv.build = build


class RealTree(unittest.TestCase):
    """This checkout, statically: the document, the registering source, Swamp and the historical fixture agree."""

    @classmethod
    def setUpClass(cls):
        cls.inventory, cls.problems = inv.build(inv.ROOT, inv.ROOT / "docs/openapi.json", None, True)

    def test_the_checkout_has_no_static_problem(self):
        inventory, problems = self.inventory, self.problems
        self.assertEqual([p for p in problems if not p.startswith("caller")], [])
        c = inventory["counts"]
        self.assertEqual((c["documented"], c["paths"], c["extension"], c["defined_in_rust"], c["historical"]),
                         (335, 248, 83, 6, 46))
        self.assertEqual(c["swamp_exercised"], 335)
        gaps = sorted(h["id"] for h in inventory["historical"] if h["gap"])
        # 2D-7 removed Station's thread title upload, the last caller of an unserved id.
        self.assertEqual(gaps, [])
        # 2B-7 retired Station's pairing calls: still historical ids, no longer GAPs.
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
        """The callers' real data, joined: these counts are this tree's (callers.md, State at this tree), read from
        source and never from traffic. Change them with the callers' rows, not to make this pass."""
        inventory, problems = self.inventory, self.problems
        self.assertEqual(problems, [])
        k = inventory["counts"]["callers"]
        self.assertEqual((k["shipped_ids"], k["conn_ids"], k["orbit_ids"], k["orbit_local_ids"], k["test_only_ids"],
                          k["allowlist_arms"]), (52, 48, 4, 2, 0, 38))
        self.assertEqual(k["unserved"], {"retirement-candidate": 0, "deferred": 2, "repair": 0, "test-only": 1})
        self.assertEqual(k["unserved_historical_gap"], 0)
        self.assertIsNone(k["non_calls"].get("inactive"))
        ops = {o["id"]: o for o in inventory["operations"]}
        self.assertEqual(sorted(i for i, o in ops.items() if "orbit" in o["use"]["products"]),
                         ["gateway-status", "node-self-enroll", "node-show", "node-whoami"])
        self.assertEqual(sorted(i for i, o in ops.items() if "local" in o["use"]["scopes"]), ["gateway-status", "node-show"])
        # Every allowlist arm's id also has a shipped call: no id counts as called on an arm alone.
        armed = {i for i, o in ops.items() if any(c["use"] == "declared" for c in o["callers"])}
        self.assertEqual(len(armed), 38)
        self.assertTrue(all(ops[i]["use"]["in_tree"] == "shipped" for i in armed))
        self.assertEqual(sorted(i for i, o in ops.items() if o["use"]["in_tree"] == "declared"),
                         ["conn-environment-unregister", "operation-cancel"])
        self.assertEqual(k["no_in_tree_client_ids"], 281)
        # Every served id without an in-tree client is still reachable outside the tree, and says so.
        for o in ops.values():
            if o["use"]["in_tree"] == "none":
                self.assertTrue(o["use"]["outside_tree"], o["id"])
        panels = [c for c in inventory["unserved_calls"] if c["path"] == "/api/v1/conn/panels"]
        self.assertEqual([(c["status"], c["use"]) for c in panels], [("test-only", "test-only")])
        push = [c for c in inventory["unserved_calls"] if c["path"] == "/api/v1/conn/me/push-device"]
        self.assertEqual([(c["status"], c["retirement"]["owner"]) for c in push], [("deferred", "Conn iPhone")])
        self.assertEqual([c for c in inventory["unserved_calls"] if "/conn/managed/" in (c["path"] or "")], [])
        self.assertEqual([c for c in inventory["unserved_calls"] if (c["path"] or "").endswith("/threads")], [])


if __name__ == "__main__":
    unittest.main()
