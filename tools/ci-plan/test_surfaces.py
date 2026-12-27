"""The monorepo selector on fake Cargo graphs: fast, no cargo. The real graphs are checked in
monorepo/test_check.py, which runs where every toolchain is installed."""

import importlib.util
from pathlib import Path
import sys
import tempfile
import unittest

# Also when loaded by path from the repository root, which puts only the root on sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import plan  # noqa: E402
import surfaces  # noqa: E402
from surfaces import Graphs, everything, select  # noqa: E402

API = "conn/apps/server/crates/conn-hub-api"
# workspace -> {folder: (name, member, [(dependency folder, kind)])}
LAYOUT = {
    "conn-core": {
        "conn/crates/conn-state": ("conn-state", True, [("conn/apps/server/crates/conn-ws", None)]),
        "conn/crates/conn-orbit": ("conn-orbit", True, [(API, None)]),
        "conn/crates/conn-ffi": ("conn-ffi", True, [("conn/crates/conn-state", None), ("conn/crates/conn-orbit", None)]),
        "conn/crates/conn-theme": ("conn-theme", True, []),
        "conn/crates/conn-testkit": ("conn-testkit", True, [("conn/crates/conn-theme", None)]),
        "conn/crates/conn-cache": ("conn-cache", True, [("conn/crates/conn-testkit", "dev")]),
        "conn/apps/server/crates/conn-ws": ("conn-ws", False, []),
        API: ("conn-hub-api", False, []),
    },
    "conn-desktop": {
        "conn/apps/gpui/crates/conn-desktop": ("conn-desktop", True, [("conn/crates/conn-state", None), ("conn/crates/conn-orbit", None)]),
        "conn/apps/gpui/crates/conn-panel-browser": ("conn-panel-browser", True, []),
        "conn/crates/conn-state": ("conn-state", False, [("conn/apps/server/crates/conn-ws", None)]),
        "conn/crates/conn-orbit": ("conn-orbit", False, [(API, None)]),
        "conn/apps/server/crates/conn-ws": ("conn-ws", False, []),
        API: ("conn-hub-api", False, []),
    },
    "conn-server": {
        "conn/apps/server/crates/conn-ws": ("conn-ws", True, []),
        "conn/apps/server/crates/conn-server": ("conn-server", True, [("conn/apps/server/crates/conn-ws", None), (API, None)]),
        API: ("conn-hub-api", False, []),
    },
    "conn-hub-api": {
        "conn/apps/server/crates/conn-hub-api": ("conn-hub-api", True, []),
    },
    "conn-decode-check": {
        "conn/apps/server/fixtures/decode-check": ("conn-fixtures-decode-check", True, [("conn/apps/server/crates/conn-ws", None)]),
        "conn/apps/server/crates/conn-ws": ("conn-ws", False, []),
    },
}
PANELS = ["apps/gpui/panels/pull-request", "apps/gpui/panels/api"]


def documents(root, layout=None):
    out = {}
    for key, packages in (layout or LAYOUT).items():
        ids = {folder: f"path+file://{root}/{folder}#{name}" for folder, (name, _, _) in packages.items()}
        rows = [{"id": ids[f], "name": n, "source": None, "manifest_path": f"{root}/{f}/Cargo.toml"}
                for f, (n, _, _) in packages.items()]
        nodes = [{"id": ids[f], "deps": [
            {"pkg": ids[dep], "dep_kinds": [{"kind": kind}]} for dep, kind in deps
        ]} for f, (_, _, deps) in packages.items()]
        out[key] = {"packages": rows, "workspace_members": [ids[f] for f, (_, m, _) in packages.items() if m],
                    "resolve": {"nodes": nodes}}
    return out


def orbit_workspace(root, packages):
    """A plan.py Workspace of `packages` (name -> (folder, [normal dependency names])) under `root`."""
    rows, nodes = [], []
    root.mkdir(parents=True)
    (root / "Cargo.toml").write_text('[workspace]\nresolver = "3"\n')
    (root / "Cargo.lock").write_text('version = 4\npackage = []\n')
    for name, (folder, deps) in packages.items():
        manifest = root / folder / "Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text(f'[package]\nname = "{name}"\n')
        rows.append({"id": name, "name": name, "version": "0.1.0", "dependencies": [],
                     "manifest_path": str(manifest), "targets": [{"doctest": False}]})
        nodes.append({"id": name, "deps": [{"pkg": dep, "dep_kinds": [{"kind": None}]} for dep in deps]})
    return plan.Workspace(root, {"packages": rows, "workspace_members": list(packages), "resolve": {"nodes": nodes}})


ROOT = Path(__file__).resolve().parents[2]
RUNNER_FIXTURE = ROOT / "crates/hub-projects/src/github/actions/testdata/gpui-runner.txt"


def runner_fixture():
    """Failed runs of conn/apps/gpui/scripts/run-tests-parallel.py as its `main` prints them, by case."""
    spec = importlib.util.spec_from_file_location("gpui_runner", ROOT / "conn/apps/gpui/scripts/run-tests-parallel.py")
    runner = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = runner
    spec.loader.exec_module(runner)

    def libtest(file, tests, message="not reconnected"):
        details = "".join(f"---- {test} stdout ----\n\nthread '{test}' (81) panicked at {file}:201:5:\n{message}\n"
                          "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n" for test in tests)
        listed = "".join(f"    {test}\n" for test in tests)
        return (f"\nrunning {len(tests) + 9} tests\n" + "".join(f"test {test} ... FAILED\n" for test in tests)
                + f"\nfailures:\n\n{details}\nfailures:\n{listed}\n"
                f"test result: FAILED. 9 passed; {len(tests)} failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.20s\n")

    device = "crates/conn-panel-device/src/tests/hub_hosts.rs"
    one = ("conn-panel-device (lib)", 101, libtest(device, ["tests::hub_hosts::hub_host_reconnects"]))
    many = ("conn-app (lib)", 101, libtest("crates/conn-app/src/lib.rs", [f"tests::many::case_{i}" for i in range(30)], "x" * 150))
    crash = ("conn-cef-host :: live_cef (test)", 101,
             "starting\nthread 'main' (9) panicked at crates/conn-cef-host/tests/live_cef.rs:33:9:\nhost did not exit\n")
    doctest = ("workspace --doc", 101, "   Doc-tests conn_ui\n"
               + libtest("crates/conn-ui/src/lib.rs", ["crates/conn-ui/src/lib.rs - button (line 12)"])
               + "error: doctest failed, to rerun pass `-p conn-ui --doc`\n")
    crowd = [(f"conn-crate{i} (lib)", 101, libtest(f"crates/conn-crate{i}/src/lib.rs", [f"tests::t{j}" for j in range(3)], "y" * 90))
             for i in range(18)]
    text = ""
    for name, failed in (("one", [one]), ("many", [one, many]), ("crash", [crash]), ("doctest", [doctest]), ("crowd", crowd)):
        text += f"=== {name}\n"
        for label, rc, out in failed:
            result = next((f" — {line}" for line in reversed(out.splitlines()) if "test result:" in line), "")
            text += f"  [FAILED (exit {rc})   1.2s] {label}{result}\n--- output: {label} ---\n{out}\n--- end: {label} ---\n"
        text += runner.failure_recap(failed, 12.3) + "\n##[error]Process completed with exit code 1.\n"
    return text


class SelectorTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        for panel in PANELS:
            (self.root / "conn" / panel).mkdir(parents=True)
            (self.root / "conn" / panel / "package.json").write_text("{}")
        # A panel folder without package.json has no Bun check of its own.
        (self.root / "conn/apps/gpui/panels/nodes-relay/src").mkdir(parents=True)
        self.graphs = Graphs(documents(self.root), self.root)
        self.loads = 0

    def select(self, *paths):
        def load():
            self.loads += 1
            return self.graphs
        return select(set(paths), self.root, load)

    def test_orbit_only_changes_run_no_conn_check_and_read_no_conn_graph(self):
        for path in ("crates/agent/src/lib.rs", "docs/index.mdx", "README.md", "dev/cargo.sh", "swamp/x.yaml"):
            with self.subTest(path):
                result = self.select(path)
                # The agent's sources hold Hub callers (the caller scan) and every crate's src/
                # can register a route. Only the light inventory step, in tooling.
                inventory = path.startswith("crates/")
                self.assertEqual(result.jobs(), {"tooling"} if inventory else set())
                self.assertEqual(result.hub_inventory, inventory)
                self.assertEqual(result.orbit_paths, {path})
                self.assertFalse(result.full)
        self.assertEqual(self.loads, 0)

    def test_shared_crate_reaches_its_users_in_every_workspace(self):
        result = self.select("conn/crates/conn-state/src/queue.rs")
        self.assertEqual(result.core, {"conn-state", "conn-ffi"})
        self.assertTrue(result.gpui)
        self.assertFalse(result.server)
        # conn-state builds into conn-ffi, so the committed Swift bindings are checked too. Every Conn
        # Rust file is read by the caller scan (a classified non-call's symbol): the light inventory.
        self.assertEqual(result.jobs(), {"conn-gpui", "conn-ios", "tooling"})

    def test_server_wire_crate_reaches_core_desktop_server_and_decode_check(self):
        result = self.select("conn/apps/server/crates/conn-ws/src/lib.rs")
        self.assertEqual(result.core, {"conn-state", "conn-ffi"})
        self.assertTrue(result.gpui and result.server and result.server_release)
        # The server's check.sh runs decode-check itself.
        self.assertFalse(result.decode_check)
        self.assertEqual(result.jobs(), {"conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios", "tooling"})

    def test_dev_edges_are_one_hop(self):
        result = self.select("conn/crates/conn-theme/src/lib.rs")
        self.assertEqual(result.core, {"conn-theme", "conn-testkit", "conn-cache"})
        self.assertFalse(result.gpui)

    def test_standalone_workspaces_win_over_the_server(self):
        result = self.select("conn/apps/server/fixtures/decode-check/src/main.rs")
        self.assertTrue(result.decode_check)
        self.assertFalse(result.server)
        self.assertTrue(self.select("conn/apps/server/fixtures/sessions/a.jsonl").decode_check)

    def test_every_hub_api_file_reaches_its_users(self):
        # conn-orbit and conn-server use the library by path, and the generator writes that
        # library's checked-in src/. Runtime sources, generator, operations.txt, tests, prose,
        # manifest and lockfile reach both clients and the server.
        for path in (f"{API}/src/ops.rs", f"{API}/src/held_session.rs", f"{API}/src/lib.rs",
                     f"{API}/Cargo.toml", f"{API}/src/bin/gen.rs", f"{API}/operations.txt",
                     f"{API}/tests/held_session.rs", f"{API}/tests/pin.rs",
                     f"{API}/README.md", f"{API}/CONTRACT.md", f"{API}/Cargo.lock"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.core, {"conn-orbit", "conn-ffi"})
                self.assertTrue(result.hub_api and result.server and result.gpui and result.ios)
                # The inventory reads operations.txt and release 2214's fixture, the caller scan its
                # sources (not the generated or the generator, which callers.json ignores, but a
                # Rust file anywhere in conn/ can hold a classified symbol); prose and manifests no.
                light = path.endswith((".rs", "operations.txt"))
                self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui", "conn-server-checks",
                                                 "conn-server-ci", "conn-ios"} | ({"tooling"} if light else set()))
                self.assertFalse(result.full or result.unknown)
                self.assertEqual(result.orbit_paths, set())
        # The whole-document pins (openapi.source, tests/openapi.sha256) are gone, and so is their
        # narrow route: a file by either name is a file of the crate and reaches its users.
        for path in (f"{API}/openapi.source", f"{API}/tests/openapi.sha256"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.core, {"conn-orbit", "conn-ffi"})
                self.assertTrue(result.hub_api and result.server and result.gpui and result.ios)

    def test_the_generators_document_checks_hub_api_without_client_fanout(self):
        # Nothing pins the whole document: a docs/openapi.json-only edit runs the API contract
        # (conn-checks / api); when a consumed wire type changes, src/types.rs or src/ops.rs changes
        # too and fans out to users.
        result = self.select("docs/openapi.json")
        self.assertTrue(result.hub_api)
        self.assertEqual(result.core, set())
        self.assertFalse(result.server or result.gpui or result.ios or result.contracts or result.full)
        self.assertEqual(result.jobs(), {"conn-checks", "tooling"})
        self.assertEqual(result.orbit_paths, {"docs/openapi.json"})

    def test_docs_beside_a_hub_api_change_neither_narrow_nor_widen(self):
        alone = self.select(f"{API}/src/bin/gen.rs")
        for docs in ("docs/concepts/x.mdx", "conn/docs/x.md", "contracts/README.md", "monorepo/README.md",
                     "conn/apps/ios/README.md", "conn/apps/server/README.md"):
            with self.subTest(docs):
                mixed = self.select(f"{API}/src/bin/gen.rs", docs)
                self.assertEqual(mixed.jobs(), alone.jobs())
                self.assertEqual(mixed.core, alone.core)
                self.assertTrue(mixed.server and mixed.gpui and mixed.ios and mixed.hub_api)
                self.assertFalse(mixed.full)
                # The docs alone select no Conn check but their own.
                narrow = self.select(docs)
                self.assertFalse(narrow.server or narrow.gpui or narrow.ios or narrow.core
                                 or narrow.hub_api or narrow.full, docs)

    def test_schema_edges(self):
        for path in ("contracts/conn-me.json", "contracts/conn-session.json", "contracts/check-hub-api.sh"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.hub_api)
                self.assertFalse(result.contracts)
                # The fixtures and the checker are read by the API job's tests, and the light inventory
                # (fixture evidence, the gate's test names).
                self.assertEqual(result.jobs(), {"conn-checks", "tooling"})
                self.assertFalse(result.full)

    def test_contracts_workspace_edges(self):
        for path in ("contracts/check_boundaries.py", "contracts/Cargo.toml", "contracts/gateway/v1/x.rs",
                     "contracts/rust-toolchain.toml"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.contracts)
                self.assertFalse(result.hub_api or result.full)
                self.assertEqual(result.jobs(), {"conn-checks"})
                self.assertTrue(result.conn_jobs()["conn_contracts"])
        self.assertEqual(self.select("contracts/README.md").jobs(), set())
        # A rename that shortens the naming audit's list is no change of an API fixture: only lint reads the list.
        for path in ("contracts/naming-exceptions.json", "contracts/naming-handoff.md"):
            self.assertEqual(self.select(path).jobs(), set(), path)
        self.assertEqual(self.select("contracts/check_naming_audit.py").jobs(), {"conn-checks"})
        self.assertTrue(self.select("Cargo.lock").contracts)
        self.assertTrue(everything(self.root, "").contracts)

    def test_the_typescript_contract_runs_its_own_check(self):
        for path in ("contracts/typescript/src/bridge.ts", "contracts/typescript/check.sh",
                     "contracts/typescript/bun.lock", "contracts/typescript/README.md"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.typescript and result.conn_jobs()["conn_typescript"])
                self.assertFalse(result.contracts or result.hub_api or result.full or result.panels)
                self.assertEqual(result.jobs(), {"conn-checks"})
        self.assertEqual(self.loads, 0)  # no Cargo graph is read for it
        # Its inputs outside its folder: the document it exports and the fixture its tests decode.
        for path in ("docs/openapi.json", "contracts/conn-session.json"):
            self.assertTrue(self.select(path).typescript, path)
        self.assertFalse(self.select("contracts/conn-me.json").typescript)
        self.assertTrue(everything(self.root, "").typescript)

    def test_the_document_sources_run_every_consumer_check(self):
        # The definitions and the offline exporter write docs/openapi.json's derived slots: the
        # contracts job, the Hub API contract and the TypeScript bridge's check, even for a
        # crate in no product graph (the exporter). Their provenance and the contracts README are
        # prose and select nothing.
        for path in ("contracts/hub-openapi/src/lib.rs", "contracts/hub-openapi/check-shape.sh",
                     "contracts/hub-openapi/Cargo.toml", "contracts/hub-openapi/tests/assemble.rs",
                     "contracts/hub-shared-operations/tests/session_contract.rs",
                     "contracts/hub-shared-operations/tests/new_contract.rs"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.contracts and result.hub_api and result.typescript)
                expected = {"conn-checks"}
                if path.startswith("contracts/hub-shared-operations/"):
                    expected.update({"tooling", "remote-control"})
                self.assertEqual(result.jobs(), expected)
                self.assertFalse(result.full or result.server_release)
        for path in ("contracts/hub-openapi/PROVENANCE.md", "contracts/hub-shared-operations/PROVENANCE.md",
                     "contracts/target-notices/PROVENANCE.md", "contracts/README.md"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.jobs(), set())
                self.assertEqual(result.orbit_paths, {path})
                self.assertFalse(result.full or result.unknown)
        # Only a crate's own top-level PROVENANCE.md is prose; a nested one is still the crate's.
        self.assertTrue(self.select("contracts/hub-openapi/src/PROVENANCE.md").hub_api)

    def test_hub_only_contract_edits_build_no_conn_client(self):
        """contracts/hub-operations is Orbit's alone: no Conn workspace resolves it (check_boundaries.py).
        An edit there writes the document's derived slots, so it runs the contracts job, the Hub API
        contract, the TypeScript check and the static inventory, and Orbit's users of the crate, never GPUI,
        conn-core, the Conn Server or iOS. The shared crate it splits from still reaches them all."""
        shared = "contracts/hub-shared-operations"
        layout = {key: dict(packages) for key, packages in LAYOUT.items()}
        for key in ("conn-core", "conn-desktop", "conn-server", "conn-hub-api"):
            name, member, deps = layout[key][API]
            layout[key][API] = (name, member, [*deps, (shared, None)])
            layout[key][shared] = ("orbit-hub-shared-operations", False, [])
        graphs = Graphs(documents(self.root, layout), self.root)
        workspace = orbit_workspace(self.root / "orbit", {
            "orbit-hub-shared-operations": (shared, []),
            "orbit-hub-operations": ("contracts/hub-operations", ["orbit-hub-shared-operations"]),
            "orbit-proto": ("crates/proto", ["orbit-hub-operations"]),
            "orbit-ext-tasks": ("crates/ext-tasks", ["orbit-hub-operations", "orbit-proto"]),
            "orbit-hub": ("crates/hub", ["orbit-hub-operations", "orbit-ext-tasks", "orbit-proto"]),
            "orbit-agent": ("crates/agent", ["orbit-proto"]),
            "orbit-dns": ("crates/dns", []),
        })
        for path in ("contracts/hub-operations/src/task.rs", "contracts/hub-operations/src/remote_control_token.rs"):
            with self.subTest(path):
                result = select({path}, self.root, graphs)
                self.assertTrue(result.contracts and result.hub_api and result.typescript)
                self.assertTrue(result.hub_inventory)
                self.assertFalse(result.gpui or result.core or result.server or result.server_packages
                                 or result.server_release or result.ios or result.ios_rust)
                jobs = result.jobs()
                self.assertEqual(jobs, {"conn-checks", "tooling", "remote-control"})
                for heavy in ("conn-gpui", "conn-ios", "conn-server-checks", "conn-server-ci"):
                    self.assertNotIn(heavy, jobs)
                conn = result.conn_jobs()
                self.assertTrue(conn["conn_contracts"] and conn["conn_hub_api"] and conn["conn_typescript"])
                self.assertFalse(result.full or result.unknown)
                self.assertEqual(result.orbit_paths, {path})
                orbit = plan.plan(workspace, None, result.orbit_paths)
                self.assertLessEqual({"orbit-hub-operations", "orbit-proto", "orbit-ext-tasks", "orbit-hub",
                                      "orbit-agent"}, set(orbit.packages))
                self.assertNotIn("orbit-hub-shared-operations", orbit.packages)
                self.assertNotIn("orbit-dns", orbit.packages)
        # The crate Conn shares still reaches conn-orbit, the Desktop, the Server and iOS.
        result = select({f"{shared}/src/conn_me.rs"}, self.root, graphs)
        self.assertTrue(result.gpui and result.server and result.ios)
        self.assertLessEqual({"conn-orbit", "conn-ffi"}, result.core)
        self.assertLessEqual({"conn-gpui", "conn-ios", "conn-server-checks"}, result.jobs())

    def test_a_contract_crate_include_runs_the_contracts_job(self):
        # A test include runs the contracts job only; a library include also reaches the users.
        tests = self.root / "contracts/exporter/tests"
        tests.mkdir(parents=True)
        (tests / "doc.rs").write_text('const D: &[u8] = include_bytes!("../../../docs/openapi.json");\n')
        (self.root / "contracts/exporter/Cargo.toml").write_text("[package]\n")
        surfaces._INCLUDES.clear()
        self.addCleanup(surfaces._INCLUDES.clear)
        result = self.select("docs/openapi.json")
        self.assertTrue(result.contracts and result.hub_api)
        self.assertEqual(self.select("contracts/conn-me.json").contracts, False)

    def test_a_fixture_conn_tests_read_runs_those_packages_not_their_dependents(self):
        # conn-orbit's and Desktop's tests read contracts/conn-session.json across the workspace
        # boundary at run time (CARGO_MANIFEST_DIR), conn-orbit's inline tests include another; a
        # library include seeds its package, so its dependents follow.
        orbit = self.root / "conn/crates/conn-orbit"
        (orbit / "src/held_session").mkdir(parents=True)
        (orbit / "Cargo.toml").write_text("[package]\n")
        (orbit / "src/held_session/tests.rs").write_text(
            'fn contract() { let path = concat!(\n    env!("CARGO_MANIFEST_DIR"),\n'
            '    "/../../../contracts/conn-session.json"\n); }\n')
        (orbit / "src/profile.rs").write_text(
            'pub fn f() {}\n#[cfg(test)]\nmod tests {\n'
            '    const ME: &str = include_str!("../../../../contracts/conn-me.json");\n}\n')
        (orbit / "src/lib.rs").write_text('const A: &str = include_str!("../../../../contracts/realtime-auth.json");\n')
        desktop = self.root / "conn/apps/gpui/crates/conn-desktop"
        (desktop / "src/app").mkdir(parents=True)
        (desktop / "Cargo.toml").write_text("[package]\n")
        (desktop / "src/app/held_session_tests.rs").write_text(
            'const P: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../../contracts/conn-session.json");\n')
        api = self.root / API
        (api / "tests").mkdir(parents=True)
        (api / "Cargo.toml").write_text("[package]\n")
        (api / "tests/pin.rs").write_text(
            'const ROOT: &str = env!("CARGO_MANIFEST_DIR");\n'
            'fn f() { format!("{ROOT}/../../../../../contracts/hub-shared-operations/tests/instance-wake.json"); '
            'format!("{ROOT}/../../../../../contracts/{name}"); }\n')
        surfaces._INCLUDES.clear()
        self.addCleanup(surfaces._INCLUDES.clear)
        result = self.select("contracts/conn-session.json")
        self.assertEqual(result.core, {"conn-orbit"})
        self.assertTrue(result.gpui and result.hub_api and result.hub_inventory)
        self.assertFalse(result.ios or result.server or result.full)
        self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui", "tooling"})
        result = self.select("contracts/conn-me.json")
        self.assertEqual((result.core, result.gpui), ({"conn-orbit"}, False))
        # A library include is a build input: conn-orbit's dependents (conn-ffi, Desktop, iOS) follow.
        result = self.select("contracts/realtime-auth.json")
        self.assertEqual(result.core, {"conn-orbit", "conn-ffi"})
        self.assertTrue(result.gpui and result.ios)
        # A read through `{ROOT}`: conn-hub-api's own tests; a path with a placeholder is not followed.
        self.assertEqual(surfaces.test_readers(self.root)["contracts/hub-shared-operations/tests/instance-wake.json"],
                         {f"{API}/tests/pin.rs"})
        self.assertNotIn("contracts/{name}", surfaces.included_by(self.root))
        # Deleted or renamed away: the reader still names the old path, so the same checks run.
        both = self.select("contracts/conn-session.json", "contracts/conn-session-v2.json")
        self.assertEqual(both.core, {"conn-orbit"})
        self.assertTrue(both.gpui)

    def test_the_hub_inventory_and_its_gate_run_on_their_inputs_and_stay_light(self):
        # The inventory's own tools and data, and the gate scripts: the API job (the join of the real
        # catalogue, negative proofs l and m) and the light inventory. Their prose: nothing.
        for path in ("contracts/hub_inventory.py", "contracts/test_hub_inventory.py",
                     "contracts/hub-inventory/inventory.json", "contracts/hub-inventory/callers.json",
                     "contracts/hub-inventory/callers.py", "contracts/hub-inventory/test_callers.py",
                     "contracts/hub-inventory/test_production_hub.py",
                     "contracts/hub-inventory/new_helper.py", "contracts/check-hub-api.sh",
                     "contracts/check-hub-negative.sh", "contracts/check-hub-lib.sh",
                     surfaces.CATALOGUE_EXPORT):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.hub_api and result.hub_inventory, path)
                self.assertFalse(result.contracts or result.core or result.server or result.full)
                self.assertEqual(result.jobs(), {"conn-checks", "tooling"})
                self.assertFalse(result.conn_jobs()["tooling_checks"])
        for path in ("contracts/hub-inventory/README.md", "contracts/hub-inventory/callers.md",
                     "contracts/README.md"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.jobs(), set())
                self.assertFalse(result.hub_inventory or result.hub_api or result.full)
        # Prose beside an inventory change neither narrows nor widens it.
        alone = self.select("contracts/hub-inventory/callers.json")
        mixed = self.select("contracts/hub-inventory/callers.json", "contracts/hub-inventory/README.md")
        self.assertEqual((mixed.jobs(), mixed.hub_api, mixed.hub_inventory),
                         (alone.jobs(), alone.hub_api, alone.hub_inventory))
        # The inventory's other inputs select the light step: the document, the registering crates'
        # sources, the definitions, Conn's operation lists, release 2214's fixture, the TypeScript
        # allowlist.
        for path in ("docs/openapi.json", "crates/hub/src/api/mod.rs", "crates/ext-conn/src/new_routes.rs",
                     "contracts/hub-shared-operations/src/conn_me.rs", f"{API}/operations.txt",
                     f"{API}/tests/release-2214.txt", "contracts/typescript/export.mjs"):
            with self.subTest(path):
                self.assertTrue(self.select(path).hub_inventory, path)
        # The gate name check resolves names in a `.rs` file below its crates' src/ and tests/, so a new
        # test file there (which could define a name twice) runs it; nothing else in those crates does.
        for crate in surfaces.GATE_CRATES:
            for path in (f"{crate}/tests/new_contract.rs", f"{crate}/src/new_module.rs"):
                with self.subTest(path):
                    self.assertTrue(self.select(path).hub_inventory, path)
        for path in ("docs/index.mdx", "crates/hub/Cargo.toml", "crates/hub/benches/x.rs",
                     "crates/hub/tests/fixture.txt", "crates/agent/tests/x.rs", "dev/cargo.sh",
                     "contracts/typescript/README.md", "README.md"):
            with self.subTest(path):
                self.assertFalse(self.select(path).hub_inventory, path)
        self.assertTrue(everything(self.root, "all").hub_inventory)

    def test_new_renamed_and_removed_callers_run_the_caller_scan(self):
        # Every file kind the scan opens below its roots, in an existing or a new file or folder: Conn's
        # native and Server Rust, Swift (the iPhone app and Orbit's macOS toolbar app), panel code and
        # manifests, scripts and extensionless scripts. A rename or removal lists both paths.
        callers = (
            "conn/crates/conn-orbit/src/fleet.rs", "conn/crates/conn-orbit/src/brand_new.rs",
            "conn/crates/conn-new-client/src/lib.rs",
            "conn/apps/server/crates/conn-server/src/orbit_link.rs", "conn/apps/server/crates/conn-server/src/thread_push.rs",
            "conn/apps/gpui/crates/conn-app/src/hub_view.rs",
            "conn/apps/ios/Conn/HubClient.swift", "conn/apps/ios/Conn/New/Calls.swift",
            "apps/macos/Sources/OrbitToolbar/HubClient.swift", "apps/macos/Sources/NewTarget/Client.swift",
            "conn/apps/gpui/panels/pull-request/src/api.ts", "conn/apps/gpui/panels/new-panel/src/client.tsx",
            "conn/apps/gpui/panels/new-panel/conn-panel.json",
            "conn/tools/orbit-call.sh", "conn/tools/release-check.py", "conn/apps/server/tools/orbit-probe.mjs",
            "conn/apps/ios/scripts/thread-inventory-hub.mjs", "conn/tools/bin/orbit-call",
            "crates/agent/src/executor/hub_client.rs",
        )
        for path in callers:
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.hub_inventory, path)
                self.assertIn("tooling", result.jobs())
                self.assertFalse(result.conn_jobs()["tooling_checks"] and not result.full)
        renamed = self.select("conn/apps/ios/Conn/Old.swift", "conn/apps/ios/Conn/New.swift")
        self.assertTrue(renamed.hub_inventory)
        # What the scan never opens: assets, prose, other JSON, generated bindings, build output.
        for path in ("conn/apps/gpui/icons/a.svg", "conn/apps/ios/docs/features.md", "conn/apps/ios/docs/features.json",
                     "conn/apps/ios/ConnCore/Generated/conn_ffi.swift", "conn/apps/gpui/panels/pull-request/dist/x.js",
                     "conn/apps/gpui/panels/pull-request/node_modules/x/index.js", "conn/tools/design-labs/x.html",
                     "apps/macos/Tests/OrbitCoreTests/ModelsTests.swift", "conn/docs/index.mdx"):
            with self.subTest(path):
                self.assertFalse(self.select(path).hub_inventory, path)

    def test_the_caller_roots_come_from_callers_json(self):
        data = self.root / surfaces.CALLERS_DATA
        data.parent.mkdir(parents=True, exist_ok=True)
        data.write_text('{"roots": ["conn/crates", "apps/elsewhere"]}')
        surfaces._CALLER_ROOTS.clear()
        self.addCleanup(surfaces._CALLER_ROOTS.clear)
        self.assertTrue(self.select("apps/elsewhere/x.ts").hub_inventory)
        self.assertFalse(self.select("apps/macos/Sources/X/Client.swift").hub_inventory)
        # Unreadable data falls back to the known roots, never to none.
        data.write_text("{")
        surfaces._CALLER_ROOTS.clear()
        self.assertTrue(self.select("apps/macos/Sources/X/Client.swift").hub_inventory)

    def test_every_file_a_gate_script_names_tests_in_selects_the_name_check(self):
        # Committed, so a change that renames or removes a test there selects it by the path alone,
        # whatever the file holds afterwards (the Hub's tests included).
        self.assertIn("crates/hub/src/api/tests/route_inventory_tests.rs", surfaces.GATE_TEST_FILES)
        self.assertIn("conn/crates/conn-orbit/src/held_session/tests.rs", surfaces.GATE_TEST_FILES)
        for path in surfaces.GATE_TEST_FILES:
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.hub_inventory)
                self.assertIn("tooling", result.jobs())

    def test_conn_orbit_negative_proof_readers_select_the_api_job(self):
        # A change that only adds a fallback renames nothing: the negative proofs themselves must run.
        orbit = "conn/crates/conn-orbit/src"
        for name in ("fleet.rs", "hub.rs", "held_session.rs", "held_session/tests.rs", "held_session/new.rs",
                     "profile.rs", "realtime.rs"):
            with self.subTest(name):
                self.assertTrue(surfaces.negative_proof_reader(f"{orbit}/{name}"))
                self.assertTrue(self.select(f"{orbit}/{name}").hub_api)
        for name in ("board.rs", "lib.rs", "profile/panels.rs", "held_session_extra.rs", "fleet.rs.orig"):
            with self.subTest(name):
                self.assertFalse(surfaces.negative_proof_reader(f"{orbit}/{name}"))
                self.assertFalse(self.select(f"{orbit}/{name}").hub_api)

    def test_orbit_proto_and_websockets_do_not_select_conn_mac_or_ios(self):
        # Hub/Orbit Agent-only crates under crates/proto/ and crates/hub-websockets/ have no
        # Cargo or file-read dependency from Conn; PR #794's diff must not select Conn for Mac or iOS.
        pr_794_paths = (
            "crates/agent/src/macos/mod.rs",
            "crates/agent/src/observer/mod.rs",
            "crates/agent/src/observer/state.rs",
            "crates/hub-core/database/migrations/2026_12_20_190000_node_offline_since.rs",
            "crates/hub-core/src/converge.rs",
            "crates/hub-core/src/db.rs",
            "crates/hub-core/src/nats_auth.rs",
            "crates/hub-core/src/presence.rs",
            "crates/hub-core/src/realtime.rs",
            "crates/hub-core/src/state.rs",
            "crates/hub-nodes/src/api/nodes.rs",
            "crates/hub-nodes/src/operations/clusters.rs",
            "crates/hub-tools/src/api/tools_tests.rs",
            "crates/hub-tools/src/operations/tools.rs",
            "crates/hub/src/api/resource_tests/tools.rs",
            "crates/hub/src/api/resource_tests/vpn.rs",
            "crates/hub/src/api/tasks_linux_placement_tests.rs",
            "crates/hub/src/api/tests.rs",
            "crates/hub/src/app.rs",
            "crates/hub/src/hub_release/app_delivery.rs",
            "crates/hub/src/hub_release/automation/fleet.rs",
            "crates/hub/src/hub_release/automation/fleet/tests.rs",
            "crates/hub/src/hub_release/macos_signing/auto.rs",
            "crates/hub/src/hub_release/macos_signing/chromium.rs",
            "crates/hub/src/hub_release/polar.rs",
            "crates/hub/src/node_maintenance.rs",
            "crates/hub/src/operations/converge.rs",
            "crates/hub/tests/support/metrics.rs",
            "crates/proto/src/kv.rs",
        )
        for paths in (
            ("crates/proto/src/kv.rs",),
            ("crates/proto/src/conn.rs",),
            ("crates/hub-websockets/src/lib.rs",),
            pr_794_paths,
        ):
            with self.subTest(paths=paths[0] if len(paths) == 1 else "pr_794"):
                result = self.select(*paths)
                self.assertEqual(result.core, set())
                self.assertFalse(result.gpui or result.gpui_scripts or result.ios or result.server)
                expected = {"tooling"}
                if any(path.startswith("crates/proto/") for path in paths):
                    expected.add("remote-control")
                self.assertEqual(result.jobs(), expected)
                self.assertTrue(result.hub_inventory)
                self.assertEqual(result.orbit_paths, set(paths))
        self.assertEqual(self.loads, 0)

        # Real GPUI dependencies still select conn-gpui (and conn-ios when conn-ffi builds them).
        orbit_client = self.select("conn/crates/conn-orbit/src/realtime.rs")
        self.assertEqual(orbit_client.core, {"conn-orbit", "conn-ffi"})
        self.assertTrue(orbit_client.gpui and orbit_client.ios)
        self.assertIn("conn-gpui", orbit_client.jobs())
        desktop = self.select("conn/apps/gpui/crates/conn-desktop/src/main.rs")
        self.assertTrue(desktop.gpui)
        self.assertIn("conn-gpui", desktop.jobs())

    def test_sdk_host_panels_starter_overlay_and_docs(self):
        self.assertTrue(self.select("conn/apps/server/helpers/sdk-host/package-lock.json").server)
        result = self.select("conn/apps/gpui/panels/pull-request/src/x.ts")
        self.assertEqual((result.panels, result.gpui, result.full), ({"apps/gpui/panels/pull-request"}, False, []))
        # Its own Bun checks only (plus the Hub caller scan); no desktop build or bundle.
        self.assertIn("conn-checks", result.jobs())
        self.assertNotIn("conn-gpui", result.jobs())
        self.assertNotIn("conn_bundle", result.conn_jobs())
        # Every hosted panel package is found on disk, with no bundle manifest to list it.
        self.assertEqual(set(surfaces.panel_folders(self.root)), set(PANELS))
        result = self.select("conn/apps/gpui/panels/nodes-relay/src/x.ts")
        self.assertEqual((result.panels, result.full), (set(), []))
        self.assertTrue(self.select("conn/tools/panel-starter/src/main.ts").panel_starter)
        result = self.select("conn/apps/gpui/crates/conn-panel-browser/src/overlay.js")
        self.assertTrue(result.overlay and result.gpui)
        result = self.select("conn/docs/index.mdx")
        self.assertEqual((result.conn_docs, result.jobs()), (True, {"conn-checks"}))

    def test_panel_files_a_crate_includes_also_check_that_crate(self):
        browser = self.root / "conn/apps/gpui/crates/conn-panel-browser"
        (browser / "src").mkdir(parents=True)
        (browser / "Cargo.toml").write_text('[package]\nname = "conn-panel-browser"\n')
        (browser / "src/addons.rs").write_text(
            '#[cfg(test)]\nmod tests {\n'
            '    const API: &str = include_str!("../../../panels/api/conn-panel.json");\n'
            '    const ICON: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../panels/pull-request/icon.svg"));\n'
            '}\n')
        manifest = "conn/apps/gpui/panels/api/conn-panel.json"
        # Changed, deleted (the include still names it) or renamed away (both paths in the diff).
        for paths in ([manifest], [manifest, "conn/apps/gpui/panels/api/conn-panel.renamed.json"]):
            with self.subTest(paths=paths):
                result = self.select(*paths)
                self.assertFalse(result.full)
                self.assertTrue(result.gpui)
                self.assertIn("apps/gpui/panels/api", result.panels)
                # A panel manifest is a caller scan input (a panel's own Hub routes).
                self.assertEqual(result.jobs(), {"conn-gpui", "conn-checks", "tooling"})
        result = self.select("conn/apps/gpui/panels/pull-request/icon.svg")
        self.assertTrue(result.gpui and "apps/gpui/panels/pull-request" in result.panels)
        # A panel file no crate includes stays a panel check, without reading the Cargo graphs.
        self.loads = 0
        for path in ("conn/apps/gpui/panels/api/src/main.ts", "conn/apps/gpui/panels/pull-request/conn-panel.json"):
            with self.subTest(path):
                result = self.select(path)
                self.assertFalse(result.gpui)
                self.assertEqual(result.jobs(), {"conn-checks", "tooling"})
                self.assertTrue(result.hub_inventory)
        self.assertEqual(self.loads, 0)

    def test_the_agents_planner_launcher_runs_the_planner_reuse_tests(self):
        result = self.select("crates/agent/src/executor/instance/fleet/runtime.rs")
        self.assertTrue(result.tooling)
        self.assertFalse(result.full)
        self.assertFalse(self.select("crates/agent/src/executor/instance/fleet.rs").tooling)

    def test_release_workflow_pin_runs_the_server_checks(self):
        result = self.select(".github/workflows/conn-server-release.yml")
        self.assertTrue(result.server and result.tooling)
        self.assertFalse(result.full)  # a publisher, not a CI definition: no cold full run
        self.assertNotIn(".github/workflows/conn-server-release.yml", surfaces.TRUSTED_PREFIXES)
        self.assertEqual(self.select("conn/.github/pull_request_template.md").jobs(), set())
        # The release workflow's own pin keeps the server checks, whose check.sh runs the release-tool
        # suite, so tooling does not repeat it.
        self.assertFalse(result.conn_jobs()["conn_release_tools"])

    def test_release_tools_run_their_suite_not_the_server_builds(self):
        """The release tools and their Node tests (edited, new or deleted) select tooling's release-tool
        step only: no server workspace, its dependents, Apple, flows or musl builds."""
        for path in ("conn/apps/server/tools/release/sign-macos.test.mjs", "conn/apps/server/tools/release/workflows.test.mjs",
                     "conn/apps/server/tools/release/gone.test.mjs", "conn/apps/server/tools/release/release-lib.mjs",
                     "conn/apps/server/tools/release/sign-macos.sh", "conn/apps/server/tools/release/README.md",
                     "conn/apps/server/tools/release/fixtures/run.json"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.release_tools)
                self.assertEqual(result.jobs(), {"tooling"})
                self.assertTrue(result.conn_jobs()["conn_release_tools"])
                self.assertFalse(result.server or result.server_release or result.core or result.gpui or result.ios)
                self.assertFalse(result.full or result.unknown)
        both = self.select("conn/apps/server/tools/release/sign-macos.test.mjs", "conn/apps/server/tools/release/workflows.test.mjs")
        self.assertEqual(both.jobs(), {"tooling"})

    def test_release_tools_with_other_changes(self):
        test = "conn/apps/server/tools/release/workflows.test.mjs"
        # With a server crate the server checks run, and their check.sh runs the suite: no repeat.
        result = self.select(test, "conn/apps/server/crates/conn-server/src/lib.rs")
        self.assertTrue(result.server)
        self.assertFalse(result.conn_jobs()["conn_release_tools"])
        # Tooling runs the light inventory for the server crate's source, not its own checks.
        self.assertEqual(result.conn_jobs()["tooling_checks"], False)
        self.assertTrue(result.hub_inventory)
        # With a core crate: the core's checks and the suite.
        result = self.select(test, "conn/crates/conn-theme/src/lib.rs")
        self.assertIn("conn-gpui", result.jobs())
        self.assertTrue(result.conn_jobs()["conn_release_tools"])
        self.assertIn("tooling", result.jobs())
        # Other server tools stay conservative (the whole server workspace), and so does an unknown path.
        self.assertTrue(self.select("conn/apps/server/tools/check.sh").server)
        self.assertTrue(self.select("conn/apps/server/tools/release-tarball.mjs").server)
        self.assertTrue(self.select("conn/unknown-folder/x").full)
        # Every check, cold: the server checks carry the suite.
        result = everything(self.root, "import")
        self.assertTrue(result.server)
        self.assertFalse(result.conn_jobs()["conn_release_tools"])

    def test_remote_control_and_its_path_dependencies(self):
        for path in ("src/main.rs", "README.md", "macos-other/Package.swift"):
            with self.subTest(path):
                result = self.select("apps/remote-control/" + path)
                self.assertEqual(result.jobs(), {"remote-control"})
                self.assertEqual(result.conn_jobs(), surfaces.Selection().conn_jobs())
        for folder in ("crates/proto", "crates/atomic-file", "crates/core-yaml", "contracts/hub-shared-operations",
                       "contracts/hub-operations", "contracts/screen-transport"):
            with self.subTest(folder):
                self.assertIn("remote-control", self.select(folder + "/src/lib.rs").jobs())
                if folder.startswith("contracts/"):
                    self.assertEqual(self.select(folder + "/PROVENANCE.md").jobs(), set())
        self.assertNotIn("remote-control", self.select("conn/crates/conn-orbit/src/lib.rs").jobs())
        for path in ("Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml", "apps/rust-toolchain",
                     "apps/.cargo/config"):
            with self.subTest(path):
                result = self.select(path)
                self.assertIn("remote-control", result.jobs())
                self.assertFalse(result.unknown)
        self.assertNotIn("remote-control", self.select("Cargo.lock").jobs())

    def test_the_service_launch_agent_runs_the_orbit_app_tests_that_read_it(self):
        result = self.select("apps/remote-control/resources/dev.hardimpact.orbit.remote-control.plist")
        self.assertEqual(result.jobs(), {"remote-control", "macos-ipc"})

    def test_screen_helper_follows_the_remote_control_swift_package(self):
        self.assertIn("screen-helpers", surfaces.CHECK_JOBS)
        for name in ("Sources/OrbitRemoteControlHelper/Encoder.swift",
                     "Tests/OrbitRemoteControlHelperTests/FrameGuardTests.swift", "Package.swift"):
            with self.subTest(name=name):
                result = self.select(f"apps/remote-control/macos/{name}")
                self.assertFalse(result.full)
                self.assertEqual(result.jobs(), {"remote-control", "screen-helpers"})
        for path in ("apps/remote-control/src/main.rs", "crates/proto/src/lib.rs", "apps/remote-control/macosOther/file",
                     "contracts/screen-transport/src/protocol.rs"):
            self.assertNotIn("screen-helpers", self.select(path).jobs())
        # A vector-only edit runs the Swift parity tests and the Rust ones beside them.
        vectors = self.select("contracts/screen-transport/fixtures/protocol-vectors.json")
        self.assertFalse(vectors.full)
        self.assertLessEqual({"remote-control", "screen-helpers"}, vectors.jobs())
        for result in (self.select("tools/ci-plan/surfaces.py"), everything(self.root, "all")):
            self.assertIn("screen-helpers", result.jobs())

    def test_orbit_macos_app_and_static_php_select_their_checks(self):
        result = self.select("apps/macos/Sources/OrbitCore/Models.swift")
        # The app's sources hold Hub callers: the light inventory's caller scan reads them.
        self.assertEqual(result.jobs(), {"macos-ipc", "tooling"})
        self.assertEqual(result.conn_jobs()["tooling_checks"], False)
        self.assertEqual(self.select("apps/macos/Tests/OrbitCoreTests/ModelsTests.swift").jobs(), {"macos-ipc"})
        self.assertFalse(result.full)
        for path in ("tools/static-php/test_build.py", "tools/static-php/definition.json", ".github/workflows/static-php.yml"):
            with self.subTest(path):
                result = self.select(path)
                self.assertIn("tooling", result.jobs())
                self.assertTrue(result.conn_jobs()["static_php"])
                self.assertFalse(result.full)
        for path in ("tools/provider-proofs/managed-cli/check.py", "tools/provider-proofs/ai-router-release/test_check.py",
                     "crates/core-yaml/core.yaml"):
            with self.subTest(path):
                result = self.select(path)
                self.assertIn("tooling", result.jobs())
                self.assertTrue(result.conn_jobs()["provider_proofs"])
                self.assertFalse(result.full or result.conn_jobs()["tooling_checks"])
        self.assertFalse(self.select("tools/static-php/build.py").provider_proofs)
        # The called workflow is trusted (proof reuse disabled via github.TRUSTED), and scoped to
        # its own check job (cold) plus tooling (workflow invariant tests).
        self.assertIn(".github/workflows/macos-ipc.yml", surfaces.TRUSTED_PREFIXES)
        result = self.select(".github/workflows/macos-ipc.yml")
        self.assertTrue(result.macos_ipc and result.clean and result.tooling and result.release_tools)
        self.assertFalse(result.full)
        self.assertEqual(result.jobs(), {"macos-ipc", "tooling"})
        mixed = self.select("apps/macos/Tests/OrbitCoreTests/ModelsTests.swift", "tools/static-php/build.py",
                            "conn/apps/server/tools/release/workflows.test.mjs")
        self.assertEqual(mixed.jobs(), {"macos-ipc", "tooling"})
        everything = surfaces.everything(self.root, "all")
        self.assertTrue(everything.macos_ipc and everything.static_php)
        self.assertEqual(everything.jobs(), set(surfaces.CHECK_JOBS) - {"lint", "rust", "rust-clippy", "nats", "macos-agent", "docs", "station-linux"})
        self.assertFalse(self.select("apps/other/x.txt").macos_ipc)

    def test_every_workflow_file_runs_the_release_tool_suite(self):
        # workflows.test.mjs reads every workflow (runner and job rules), so a workflow change runs it.
        result = self.select(".github/workflows/static-php.yml")
        self.assertEqual(result.jobs(), {"tooling"})
        self.assertTrue(result.conn_jobs()["conn_release_tools"])
        self.assertFalse(self.select(".github/dependabot.yml").release_tools)

    def test_workspace_and_conn_wide_files(self):
        self.assertEqual(self.select("conn/Cargo.lock").core, {""})
        result = self.select("conn/apps/server/Cargo.toml")
        self.assertTrue(result.server)
        self.assertEqual(result.core, {"conn-state", "conn-ffi", "conn-orbit"} - {"conn-orbit"})
        result = self.select("conn/rustfmt.toml")
        self.assertEqual(result.core, {""})
        self.assertTrue(result.gpui and result.server and result.hub_api)
        result = self.select("conn/apps/server/rust-toolchain.toml")
        self.assertTrue(result.server and result.hub_api)

    def test_rename_and_delete_select_both_sides(self):
        # A crate moved from core into the server: the old path no longer has a package.
        result = self.select("conn/crates/conn-gone/src/lib.rs", "conn/apps/server/crates/conn-server/src/moved.rs")
        self.assertEqual(result.core, {""})
        self.assertTrue(result.server)
        self.assertIn("conn/crates/conn-gone/src/lib.rs", result.unknown)
        # A crate moved from Conn to Orbit selects both products.
        result = self.select("conn/crates/conn-theme/src/lib.rs", "crates/theme/src/lib.rs")
        self.assertIn("conn-theme", result.core)
        self.assertIn("crates/theme/src/lib.rs", result.orbit_paths)

    def test_unknown_paths_are_conservative(self):
        for path in ("conn/apps/README.md", "conn/new-dir/x", "newtop/x", ".gitmodules"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.full)
                self.assertEqual(result.jobs(), everything(self.root, "").jobs())
        result = self.select("conn/apps/server/lints/x.toml")
        self.assertTrue(result.server and not result.full)
        self.assertEqual(self.select("conn/tools/design-labs/x.html").jobs(), set())

    def test_ci_definitions_selector_and_import_record_verify_everything_clean(self):
        for path in (".github/workflows/ci.yml",
                     "tools/ci-plan/gate.py", "monorepo/import.json", "monorepo/check.py"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.full and result.clean and result.tooling)
                self.assertEqual(result.jobs(), everything(self.root, "").jobs())
        # The release selector knows these as CI tools even when a check script was deleted.
        self.assertEqual(self.select("monorepo/check.py", "monorepo/removed.py").unknown, [])
        # Called workflows run their own check job clean + tooling (not unrelated products).
        for path, expected_jobs in (
            (".github/workflows/conn-checks.yml", {"conn-checks", "tooling"}),
            (".github/workflows/conn-gpui-checks.yml", {"conn-gpui", "tooling"}),
            (".github/workflows/conn-server-checks.yml", {"conn-server-checks", "conn-server-ci", "tooling"}),
            (".github/workflows/conn-server-ci.yml", {"conn-server-ci", "tooling"}),
            (".github/workflows/conn-ios-checks.yml", {"conn-ios", "tooling"}),
            (".github/workflows/macos-ipc.yml", {"macos-ipc", "tooling"}),
            (".github/workflows/apple-signing-inputs.yml", {"tooling"}),
        ):
            with self.subTest(scoped=path):
                result = self.select(path)
                self.assertFalse(result.full)
                self.assertEqual(result.clean, path != ".github/workflows/apple-signing-inputs.yml")
                self.assertTrue(result.tooling and result.release_tools)
                self.assertEqual(result.jobs(), expected_jobs)
        # Trusted test files run tooling only (never fan out to full cold product builds).
        for path in ("tools/ci-plan/test_plan.py", "tools/ci-plan/test_workflows.py", "monorepo/test_check.py"):
            with self.subTest(test_file=path):
                result = self.select(path)
                self.assertFalse(result.full or result.clean)
                self.assertEqual(result.jobs(), {"tooling"})
        result = self.select(".github/workflows/static-php.yml")
        self.assertEqual((result.jobs(), result.clean), ({"tooling"}, False))

    def test_live_proofs_run_only_their_offline_tests(self):
        proof = self.select("proofs/world.ts", "proofs/firewall-rule/create.test.ts")
        self.assertFalse(proof.full or proof.clean)
        self.assertEqual(proof.jobs(), {"tooling"})
        self.assertTrue(proof.conn_jobs()["proofs_offline"])
        self.assertFalse(proof.tooling)
        self.assertFalse(self.select("docs/README.md").conn_jobs()["proofs_offline"])
        for pinned in ("crates/proto/src/nats.rs", "crates/ext-metrics/src/exporters.rs"):
            self.assertTrue(self.select(pinned).proofs_offline, pinned)
        workflow = self.select(".github/workflows/proofs-spike.yml")
        self.assertTrue(workflow.proofs_offline)
        self.assertEqual(workflow.jobs(), {"tooling"})
        self.assertTrue(workflow.release_tools)
        for path in ("tools/ci-plan/surfaces.py", "unknown-proof/world.ts"):
            self.assertTrue(self.select(path).full)

    def test_large_diffs(self):
        # Over 300 paths (GitHub's file list limit) is planned path by path, not truncated.
        docs = {f"conn/docs/page-{i}.mdx" for i in range(450)}
        result = self.select(*docs, "conn/crates/conn-theme/src/lib.rs")
        self.assertFalse(result.full)
        self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui", "tooling"})
        self.assertIn("conn-theme", result.core)
        # Over LARGE_DIFF is an import: everything, and Orbit still sees its own paths.
        paths = {f"conn/docs/p{i}.mdx" for i in range(surfaces.LARGE_DIFF)} | {"crates/agent/src/lib.rs"}
        result = self.select(*paths)
        self.assertTrue(result.full and result.clean)
        self.assertEqual(result.jobs(), everything(self.root, "").jobs())
        self.assertEqual(result.orbit_paths, {"crates/agent/src/lib.rs"})
        # An import runs cold whatever it holds: CI definitions included, or only inert paths.
        for extra in (set(), {".github/workflows/ci.yml", "tools/ci-plan/gate.py"}):
            with self.subTest(extra=sorted(extra)):
                inert = {f"conn/tools/design-labs/p{i}.html" for i in range(surfaces.LARGE_DIFF + 1)}
                result = self.select(*inert, *extra)
                self.assertTrue(result.full and result.clean)
                self.assertIn("conn-ios", result.jobs())
        # Exactly LARGE_DIFF paths is not an import.
        inert = {f"conn/tools/design-labs/p{i}.html" for i in range(surfaces.LARGE_DIFF)}
        self.assertEqual((self.select(*inert).full, self.select(*inert).clean), ([], False))

    def test_ios_only_changes_select_the_ios_checks(self):
        for path in ("conn/apps/ios/Conn/ThreadView.swift", "conn/apps/ios/project.yml",
                     "conn/apps/ios/Conn.xcodeproj/project.pbxproj",
                     "conn/apps/ios/ConnCore/Generated/conn_ffi.swift",
                     "conn/apps/ios/ConnCore/Generated/conn_ffiFFI.h",
                     "conn/apps/ios/scripts/ios-bindings.sh", "conn/apps/ios/scripts/build-core.sh",
                     "conn/apps/ios/ConnTests/PrettyJSONTests.swift"):
            with self.subTest(path):
                result = self.select(path)
                # Swift and the scripts are caller scan inputs; the project, the generated bindings
                # (skipped by the scan) are not.
                scanned = path.endswith((".swift", ".sh")) and "/Generated/" not in path
                self.assertEqual(result.jobs(), {"conn-ios"} | ({"tooling"} if scanned else set()))
                self.assertEqual(result.hub_inventory, scanned)
                self.assertFalse(result.full or result.core or result.gpui)
        self.assertEqual(self.loads, 0)

    def test_standalone_ios_prose_selects_no_check(self):
        for path in ("conn/apps/ios/README.md", "conn/apps/ios/docs/features.md",
                     "conn/apps/ios/scripts/thread-qa/README.md"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.jobs(), set())
                self.assertFalse(result.full or result.unknown or result.ios)
        self.assertEqual(self.loads, 0)

    def test_ios_inputs_beside_the_prose_still_select_the_ios_checks(self):
        # Adjacent files, other Markdown in the app or its targets, and new folders stay checked.
        for path in ("conn/apps/ios/scripts/thread-qa/check.py", "conn/apps/ios/scripts/thread-qa/lab.py",
                     "conn/apps/ios/scripts/thread-qa/report.json", "conn/apps/ios/scripts/thread-qa/NOTES.md",
                     "conn/apps/ios/scripts/README.md", "conn/apps/ios/docs/features.json",
                     "conn/apps/ios/docs/sub/x.md", "conn/apps/ios/Conn/Help.md", "conn/apps/ios/ConnTests/x.md",
                     "conn/apps/ios/README.txt", "conn/apps/ios/.gitignore"):
            with self.subTest(path):
                # The scan reads scripts and extensionless files; a JSON file only as a panel manifest.
                scanned = path.endswith((".py", ".gitignore"))
                self.assertEqual(self.select(path).jobs(), {"conn-ios"} | ({"tooling"} if scanned else set()))
        # A mixed diff (a rename or delete lists both paths) keeps the checked side's selection.
        for paths in (("conn/apps/ios/README.md", "conn/apps/ios/project.yml"),
                      ("conn/apps/ios/docs/features.md", "conn/apps/ios/Conn/Features.swift")):
            with self.subTest(paths=paths):
                self.assertEqual(self.select(*paths).jobs() - {"tooling"}, {"conn-ios"})
        # Prose beside a shared crate change keeps that crate's users.
        result = self.select("conn/apps/ios/README.md", "conn/crates/conn-ffi/src/lib.rs")
        self.assertTrue({"conn-gpui", "conn-ios"} <= result.jobs())

    def test_the_cross_product_guide_is_prose_and_the_rest_of_monorepo_stays_trusted(self):
        result = self.select("monorepo/README.md")
        self.assertEqual((result.jobs(), result.full, result.clean, result.unknown), (set(), [], False, []))
        self.assertEqual(result.orbit_paths, {"monorepo/README.md"})
        for path in ("monorepo/check.py", "monorepo/task-check.sh", "monorepo/import.json",
                     "monorepo/NOTES.md", "monorepo/docs/README.md", "monorepo/README.md.orig",
                     "tools/ci-plan/README.md", ".github/workflows/ci.yml"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.full and result.clean, path)
                self.assertEqual(result.jobs(), everything(self.root, "").jobs())
        # Beside a full-trusted input (a mixed diff), every check still runs cold.
        for paths in (("monorepo/README.md", "monorepo/check.py"),
                      ("monorepo/README.md", "tools/ci-plan/surfaces.py")):
            with self.subTest(paths=paths):
                result = self.select(*paths)
                self.assertTrue(result.full and result.clean)
        # Beside a scoped workflow, its own check runs cold plus tooling.
        scoped = self.select("monorepo/README.md", ".github/workflows/conn-ios-checks.yml")
        self.assertEqual((scoped.jobs(), scoped.clean, bool(scoped.full)), ({"conn-ios", "tooling"}, True, False))

    def test_the_prose_patterns_catch_only_the_named_files(self):
        for path in ("conn/apps/ios/README.md", "conn/apps/ios/CHANGES.md", "conn/apps/ios/docs/features.md",
                     "conn/apps/ios/scripts/thread-qa/README.md", "monorepo/README.md",
                     ".agents/skills/x/SKILL.md", ".agents/skills/x/references/y.md"):
            self.assertTrue(surfaces.is_prose(path), path)
        for path in ("conn/apps/ios/docs/sub/x.md", "conn/apps/ios/docs/features.md/x",
                     "conn/apps/ios/README.md/x", "conn/apps/ios/Conn/README.md", "conn/apps/ios/ConnTests/a.md",
                     "conn/apps/ios/scripts/README.md", "conn/apps/ios/scripts/thread-qa/NOTES.md",
                     "conn/apps/ios/scripts/thread-qa/sub/README.md", "conn/apps/ios/README.mdx",
                     "conn/apps/ios/README.MD", "conn/apps/ios/docs/features.mdx", "conn/apps/server/README.md",
                     "conn/apps/iosx/README.md", "monorepo/docs/README.md", "monorepo/README.md.orig",
                     "README.md", "x/monorepo/README.md",
                     ".agents/skills/x/scripts/prepare.py", ".agents/skills/x/agents/openai.yaml",
                     ".agents/skills/x/references/y.py", ".agents/skills/x/references/y.yaml",
                     ".agents/skills/x/references/sub/y.md", ".agents/skills/x/scripts/README.md",
                     ".agents/skills/x/README.md", ".agents/skills/SKILL.md", ".agents/README.md",
                     ".agents/skills/x/SKILL.md/x", "conn/.agents/skills/x/SKILL.md", ".claude/skills/x/SKILL.md"):
            self.assertFalse(surfaces.is_prose(path), path)

    def test_conn_ffi_inputs_select_ios_and_dev_only_users_do_not(self):
        self.assertIn("conn-ios", self.select("conn/crates/conn-ffi/src/lib.rs").jobs())
        self.assertIn("conn-ios", self.select("conn/crates/conn-orbit/src/realtime.rs").jobs())
        self.assertIn("conn-ios", self.select("conn/Cargo.lock").jobs())
        self.assertNotIn("conn-ios", self.select("crates/proto/src/conn.rs").jobs())
        # conn-testkit is only a dev dependency of conn-cache, and conn-theme is not in conn-ffi.
        self.assertNotIn("conn-ios", self.select("conn/crates/conn-theme/src/lib.rs").jobs())
        self.assertNotIn("conn-ios", self.select("conn/apps/gpui/crates/conn-panel-browser/src/a.rs").jobs())

    def test_a_surfaced_path_that_selects_nothing_runs_everything(self):
        original = surfaces.Selection.jobs
        surfaces.Selection.jobs = lambda self: set() if not self.full else original(self)
        try:
            result = self.select("conn/apps/ios/project.yml")
        finally:
            surfaces.Selection.jobs = original
        self.assertTrue(result.full)
        self.assertIn("selected no check for conn/apps/ios/project.yml", result.full[0])

    def test_server_release_workflow_before_and_after_the_move(self):
        for path in surfaces.SERVER_RELEASE_WORKFLOWS:
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.server and not result.full)

    def test_everything_selects_every_conn_job(self):
        jobs = everything(self.root, "").jobs()
        self.assertEqual(jobs, set(surfaces.CHECK_JOBS) - {"lint", "rust", "rust-clippy", "nats", "macos-agent", "docs", "station-linux"})

    def test_ios_swift_only_skips_rust_bindings_while_rust_or_project_edits_run_them(self):
        for path in ("conn/apps/ios/Conn/ThreadView.swift",
                     "conn/apps/ios/ConnTests/PrettyJSONTests.swift",
                     "conn/apps/ios/ConnUITests/AppTests.swift",
                     "conn/apps/ios/scripts/thread-qa/check.py"):
            with self.subTest(swift_only=path):
                result = self.select(path)
                self.assertTrue(result.ios)
                self.assertFalse(result.ios_rust)
                self.assertFalse(result.conn_jobs()["conn_ios_rust"])
        for path in ("conn/crates/conn-ffi/src/lib.rs",
                     "conn/apps/ios/project.yml",
                     "conn/apps/ios/ConnCore/Generated/conn_ffi.swift",
                     "conn/apps/ios/scripts/build-core.sh",
                     "conn/apps/ios/scripts/ios-bindings.sh"):
            with self.subTest(needs_rust=path):
                result = self.select(path)
                self.assertTrue(result.ios and result.ios_rust)
                self.assertTrue(result.conn_jobs()["conn_ios_rust"])

    def test_conn_server_package_scoping_narrows_crate_edits_and_keeps_workspace_wide_full(self):
        # A change to conn-server (leaf binary crate) scopes server_packages to conn-server alone.
        leaf = self.select("conn/apps/server/crates/conn-server/src/main.rs")
        self.assertTrue(leaf.server)
        self.assertEqual(leaf.server_packages, {"conn-server"})
        self.assertEqual(leaf.conn_jobs()["conn_server_packages"], "conn-server")
        # Workspace-wide files run the entire server workspace (--workspace).
        wide = self.select("conn/apps/server/Cargo.lock")
        self.assertTrue(wide.server)
        self.assertEqual(wide.conn_jobs()["conn_server_packages"], "--workspace")

    def test_orbit_embedded_conn_scripts_reach_orbit_paths_and_gpui_scripts_stay_known(self):
        agent_dir = self.root / "crates/agent/src/macos"
        agent_dir.mkdir(parents=True)
        (self.root / "crates/agent/Cargo.toml").write_text('[package]\nname = "orbit-agent"\n')
        (agent_dir / "polar_release.rs").write_text(
            'const R: &[u8] = include_bytes!("../../../../conn/apps/ios/scripts/ios_release.py");\n'
        )
        (agent_dir / "app_sign.rs").write_text(
            'const M: &[u8] = include_bytes!("../../../../conn/apps/gpui/scripts/mini_sign_chromium_runtime.py");\n'
        )
        surfaces._ORBIT_INCLUDES.clear()
        self.addCleanup(surfaces._ORBIT_INCLUDES.clear)

        for path in ("conn/apps/ios/scripts/ios_release.py",):
            with self.subTest(path=path):
                result = self.select(path)
                self.assertEqual(result.orbit_paths, {path})
                self.assertTrue(result.ios)
                self.assertEqual(result.unknown, [])

        mini = self.select("conn/apps/gpui/scripts/mini_sign_chromium_runtime.py")
        self.assertEqual(mini.orbit_paths, {"conn/apps/gpui/scripts/mini_sign_chromium_runtime.py"})
        self.assertTrue(mini.gpui_scripts and mini.conn_jobs()["conn_mac_scripts"])
        self.assertFalse(mini.gpui or mini.full)
        self.assertEqual(mini.jobs(), {"conn-gpui"})
        self.assertEqual(mini.unknown, [])

        # Unembedded GPUI scripts select only conn-gpui scripts (no orbit_paths, no unknown, no macOS build).
        for path in (
            "conn/apps/gpui/scripts/bundle-app.sh",
            "conn/apps/gpui/scripts/test-bundle-app.sh",
            "conn/apps/gpui/scripts/chromium_runtime.py",
            "conn/apps/gpui/scripts/test_chromium_runtime.py",
            "conn/apps/gpui/scripts/test_mini_sign_chromium_runtime.py",
        ):
            with self.subTest(gpui_script=path):
                result = self.select(path)
                self.assertEqual(result.orbit_paths, set())
                self.assertTrue(result.gpui_scripts and result.conn_jobs()["conn_mac_scripts"])
                self.assertFalse(result.gpui or result.full)
                self.assertEqual(result.jobs(), {"conn-gpui"})
                self.assertEqual(result.unknown, [])

        # Unembedded iOS script stays out of orbit_paths.
        other_ios = self.select("conn/apps/ios/scripts/check_project.py")
        self.assertEqual(other_ios.orbit_paths, set())
        self.assertTrue(other_ios.ios)

    def scope(self, *paths, orbit=None):
        """The published scope of a diff over the fake Conn graphs and an Orbit workspace."""
        orbit = orbit or self.orbit
        selection = self.select(*(set(paths) - surfaces.planner_inputs(set(paths))))
        planned = plan.plan(orbit, None, selection.orbit_paths)
        return surfaces.attribution_scope(
            {"run": 1}, Path(__file__).resolve().parents[2], set(paths), self.graphs, selection,
            orbit_known=set(orbit.paths),
            orbit_direct=set(planned.direct), orbit_affected=set(planned.packages))

    def test_attribution_uses_consumers_and_recent_peers(self):
        """The planner's half: what a whole diff can break, to the package. The Hub compares it with recent peers
        (crates/hub/src/api/extensions_tests/tasks_merge/red_ci.rs, the test of the same name)."""
        self.orbit = orbit_workspace(self.root / "orbit", {
            "orbit-proto": ("crates/proto", []),
            "orbit-agent": ("crates/agent", ["orbit-proto"]),
            "orbit-hub": ("crates/hub", ["orbit-agent"]),
            "orbit-dns": ("crates/dns", []),
        })
        self.orbit.dev["orbit-dns"].add("orbit-proto")
        # Prose reaches no package, whichever job runs a whole workspace.
        prose = self.scope("docs/guide.md")
        self.assertEqual((prose["direct"], prose["related"], prose["suites"]), ([], [], []))
        self.assertTrue(prose["complete"])
        self.assertLessEqual({"conn-panel-browser", "orbit-agent", "conn-server"}, set(prose["known"]))
        # Normal and build consumers follow transitively; a dev consumer is one hop.
        self.assertEqual(self.scope("crates/proto/src/lib.rs")["related"],
                         ["orbit-agent", "orbit-hub", "orbit-proto", "remote-control"])
        dns = self.scope("crates/dns/src/lib.rs")
        self.assertEqual((dns["direct"], dns["related"]), (["orbit-dns"], ["orbit-dns", "orbit-proto"]))
        # A Conn crate reaches its users in the other workspaces, never the whole Desktop workspace its job tests.
        wire = self.scope("conn/apps/server/crates/conn-ws/src/lib.rs")
        self.assertEqual(wire["direct"], ["conn-ws"])
        self.assertLessEqual({"conn-desktop", "conn-state", "conn-server"}, set(wire["related"]))
        self.assertNotIn("conn-panel-browser", wire["related"])
        self.assertIn("conn-panel-browser", wire["known"])
        self.assertIn("conn-cache", self.scope("conn/crates/conn-testkit/src/lib.rs")["related"])
        # Both ends of a rename, a deletion among them, and a change in both products.
        both = self.scope("crates/dns/src/old.rs", "crates/agent/src/new.rs", "conn/crates/conn-theme/src/gone.rs")
        self.assertEqual(both["direct"], ["conn-theme", "orbit-agent", "orbit-dns"])
        self.assertEqual(both["paths"], sorted(both["paths"]))
        self.assertEqual(len(both["paths"]), 3)
        # A workspace manifest reaches every member.
        self.assertIn("conn-panel-browser", self.scope("conn/apps/gpui/Cargo.lock")["related"])
        # A planner or workflow edit relates to the planning suites and the workflow it edits, and calls no package
        # affected only because it runs every check.
        def suites(*paths):
            return {(entry["job"], entry["suite"], entry["prefix"]) for entry in self.scope(*paths)["suites"]}

        planner = self.scope("tools/ci-plan/plan.py", "crates/dns/src/lib.rs")
        self.assertEqual(planner["related"], dns["related"])
        self.assertIn("tools/ci-plan/plan.py", planner["paths"])
        lint, tooling = "Format and planner tests", "CI and monorepo tooling"
        self.assertLessEqual({(lint, "unittest", "test_plan."), (tooling, "unittest", "monorepo.test_check.")},
                             suites("tools/ci-plan/plan.py"))
        self.assertIn(("Conn iOS / ", "", ""), suites(".github/workflows/conn-ios-checks.yml"))
        # One job runs independent suites: a change relates only to those that test it, never to the whole job.
        static_php = suites("tools/static-php/build.py")
        self.assertTrue(static_php)
        self.assertTrue(all(job == tooling and not prefix.startswith("monorepo.") for job, _, prefix in static_php))
        self.assertIn((tooling, "bun", "proofs/offline/"), suites("proofs/run.ts"))
        self.assertEqual(suites("crates/dns/src/lib.rs"), set())
        # Two suites of that job have a `test_check.py` each: only the changed one's classes are named.
        cli = "test_check.ManagedCliCheckTests."
        router = {prefix for _, _, prefix in suites("tools/provider-proofs/ai-router-release/check.py")}
        self.assertIn("test_check.Probes.", router)
        self.assertFalse(router & {cli, "test_check."})
        self.assertEqual({prefix for _, _, prefix in suites("tools/provider-proofs/managed-cli/check.py")}, {cli})
        self.assertLessEqual({cli} | router, {prefix for _, _, prefix in suites("crates/core-yaml/core.yaml")})
        # A selection that runs every check for an unknown path relates to no suite either.
        self.assertEqual(suites("newthing/file.txt"), set())
        # A path the selector does not know leaves the scope incomplete, so it proves nothing unrelated.
        self.assertFalse(self.scope("newthing/file.txt")["complete"])

    def test_scope_job_names_are_the_workflows_own(self):
        root = Path(__file__).resolve().parents[2]
        ci = (root / ".github/workflows/ci.yml").read_text()
        self.assertEqual(set(surfaces.CHECK_JOB_NAMES), set(surfaces.CHECK_JOBS))
        for name in (surfaces.SCOPE_AGGREGATE, *surfaces.CHECK_JOB_NAMES.values()):
            with self.subTest(name):
                shown = name.removesuffix(" / ")
                self.assertIn(f"    name: {shown}" + ("$" if shown.endswith("(") else "\n"), ci)
        # The aggregate needs the verdict, and the verdict every check job.
        required = ci[ci.index("\n  required:\n"):]
        self.assertRegex(required[:required.index("steps:")], r"needs: \[[^\]]*\bverdict\b")
        for job, folder, *_ in surfaces.UNITTEST_SUITES:
            self.assertTrue(list((root / folder).glob("test_*.py")), folder)
            self.assertIn(job, surfaces.CHECK_JOB_NAMES)

    def test_the_hub_reads_the_scope_the_planner_writes(self):
        root = Path(__file__).resolve().parents[2]
        attribution = (root / "crates/ext-tasks/src/pulls/attribution.rs").read_text()
        for prefix in surfaces.PLANNER_INPUTS:
            self.assertIn(f'"{prefix}"', attribution)
        reader = (root / "crates/hub-projects/src/github/actions/failures.rs").read_text()
        self.assertIn(f"const SCOPE_VERSION: u32 = {surfaces.SCOPE_VERSION};", reader)
        self.assertIn(f"const SCOPE_BYTES: usize = {surfaces.SCOPE_BYTES // 1024} * 1024;", reader)
        ci = (root / ".github/workflows/ci.yml").read_text()
        self.assertIn(f"name: ci-scope-v{surfaces.SCOPE_VERSION}-attempt-${{{{ github.run_attempt }}}}", ci)

    def test_the_hub_reads_what_the_gpui_test_runner_prints(self):
        """The fixture the Hub's log reader is tested on is this runner's real output, so neither changes alone:
        `python3 tools/ci-plan/test_surfaces.py write-runner-fixture` writes it again."""
        self.assertEqual(RUNNER_FIXTURE.read_text(), runner_fixture())

    def test_glob_star_does_not_cross_folders(self):
        self.assertTrue(surfaces.match("conn/README.md", "conn/*.md"))
        self.assertFalse(surfaces.match("conn/crates/a/README.md", "conn/*.md"))
        self.assertTrue(surfaces.match("conn/apps/server/.claude/x/y", "conn/apps/*/.claude/**"))
        self.assertFalse(surfaces.match("conn/apps/server/.claude", "conn/apps/*/.claude/**"))

    def test_no_unindexed_cross_product_manifest_dir_escapes_in_conn_rust(self):
        # Cross-product reads from `conn/` tests that escape `conn/` via CARGO_MANIFEST_DIR
        # (`..`) are invisible to `surfaces.included_by` unless either indexed by a literal
        # CARGO_MANIFEST_DIR join or explicitly mirrored in a fast static contract check.
        # Keep this allowlist exact so a new cross-product read cannot slip past CI selection.
        import os
        import posixpath
        import re

        allowed_escapes = {
            # OpenAPI & http_only invariants are also enforced on Linux by
            # `contracts/test_hub_inventory.py::CredentialGuard` whenever
            # `docs/openapi.json`, `crates/*/src/**`, or `conn/**/*.rs` changes.
            "conn/apps/gpui/crates/conn-panel-service/src/api_send_guard_tests.rs",
        }
        join_re = re.compile(
            r'env!\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*\)?\s*\.join\(\s*"([^"]+)"\s*\)'
        )
        repo_root = Path(__file__).resolve().parents[2]
        found_escapes = set()
        for folder, dirs, files in os.walk(repo_root / "conn"):
            dirs[:] = [d for d in dirs if d not in surfaces.SKIP_DIRS]
            for file in files:
                if not file.endswith(".rs"):
                    continue
                source = Path(folder) / file
                joins = join_re.findall(source.read_text(errors="ignore"))
                if not joins:
                    continue
                rel = source.relative_to(repo_root).as_posix()
                manifest = next((p for p in source.parents if (p / "Cargo.toml").exists()), None)
                if manifest is None:
                    continue
                manifest_rel = manifest.relative_to(repo_root).as_posix()
                for joined in joins:
                    target = posixpath.normpath(posixpath.join(manifest_rel, joined))
                    if not surfaces.under(target, "conn") and (
                        target not in surfaces.included_by(repo_root)
                        or (repo_root / target).is_dir()
                    ):
                        found_escapes.add(rel)
        self.assertEqual(
            found_escapes,
            allowed_escapes,
            "Every Conn Rust file escaping `conn/` via CARGO_MANIFEST_DIR must either be indexed "
            "by surfaces.included_by or backed by an explicit cross-surface contract gate.",
        )


if __name__ == "__main__":
    if sys.argv[1:] == ["write-runner-fixture"]:
        RUNNER_FIXTURE.write_text(runner_fixture())
    else:
        unittest.main()
