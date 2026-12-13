"""The monorepo selector on fake Cargo graphs: fast, no cargo. The real graphs are checked in
monorepo/test_check.py, which runs where every toolchain is installed."""

from pathlib import Path
import tempfile
import unittest

import surfaces
from surfaces import Graphs, everything, select

NATS = "async-nats 0.53.0 (git+https://github.com/nats-io/nats.rs?rev=5e70#5e70)"
API = "conn/apps/server/crates/conn-gateway-api"
# workspace -> {folder: (name, member, [(dependency folder or NATS, kind)])}
LAYOUT = {
    "conn-core": {
        "conn/crates/conn-state": ("conn-state", True, [("conn/apps/server/crates/conn-ws", None)]),
        "conn/crates/conn-orbit": ("conn-orbit", True, [(NATS, None), (API, None)]),
        "conn/crates/conn-ffi": ("conn-ffi", True, [("conn/crates/conn-state", None), ("conn/crates/conn-orbit", None)]),
        "conn/crates/conn-theme": ("conn-theme", True, []),
        "conn/crates/conn-testkit": ("conn-testkit", True, [("conn/crates/conn-theme", None)]),
        "conn/crates/conn-cache": ("conn-cache", True, [("conn/crates/conn-testkit", "dev")]),
        "conn/apps/server/crates/conn-ws": ("conn-ws", False, []),
        API: ("conn-gateway-api", False, []),
    },
    "conn-desktop": {
        "conn/apps/gpui/crates/conn-desktop": ("conn-desktop", True, [("conn/crates/conn-state", None), ("conn/crates/conn-orbit", None)]),
        "conn/apps/gpui/crates/conn-panel-browser": ("conn-panel-browser", True, []),
        "conn/crates/conn-state": ("conn-state", False, [("conn/apps/server/crates/conn-ws", None)]),
        "conn/crates/conn-orbit": ("conn-orbit", False, [(NATS, None), (API, None)]),
        "conn/apps/server/crates/conn-ws": ("conn-ws", False, []),
        API: ("conn-gateway-api", False, []),
    },
    "conn-server": {
        "conn/apps/server/crates/conn-ws": ("conn-ws", True, []),
        "conn/apps/server/crates/conn-server": ("conn-server", True, [("conn/apps/server/crates/conn-ws", None), (NATS, None), (API, None)]),
        API: ("conn-gateway-api", False, []),
    },
    "conn-gateway-api": {
        "conn/apps/server/crates/conn-gateway-api": ("conn-gateway-api", True, []),
    },
    "conn-decode-check": {
        "conn/apps/server/fixtures/decode-check": ("conn-fixtures-decode-check", True, [("conn/apps/server/crates/conn-ws", None)]),
        "conn/apps/server/crates/conn-ws": ("conn-ws", False, []),
    },
}
PANELS = ["apps/gpui/panels/tasks", "apps/gpui/panels/api"]


def documents(root):
    out = {}
    for key, packages in LAYOUT.items():
        ids = {folder: f"path+file://{root}/{folder}#{name}" for folder, (name, _, _) in packages.items()}
        rows = [{"id": ids[f], "name": n, "source": None, "manifest_path": f"{root}/{f}/Cargo.toml"}
                for f, (n, _, _) in packages.items()]
        rows.append({"id": NATS, "name": "async-nats", "source": "git+https://github.com/nats-io/nats.rs",
                     "manifest_path": "/cargo/git/async-nats/Cargo.toml"})
        nodes = [{"id": ids[f], "deps": [
            {"pkg": NATS if dep == NATS else ids[dep], "dep_kinds": [{"kind": kind}]} for dep, kind in deps
        ]} for f, (_, _, deps) in packages.items()]
        nodes.append({"id": NATS, "deps": []})
        out[key] = {"packages": rows, "workspace_members": [ids[f] for f, (_, m, _) in packages.items() if m],
                    "resolve": {"nodes": nodes}}
    return out


class SelectorTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        panels = self.root / "conn/apps/gpui/panels"
        for panel in PANELS + ["apps/gpui/panels/nodes-relay"]:
            (self.root / "conn" / panel).mkdir(parents=True)
            (self.root / "conn" / panel / "package.json").write_text("{}")
        (panels / "bundled-panels.txt").write_text("# bundled\n" + "\n".join(PANELS) + "\n")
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
                self.assertEqual(result.jobs(), set())
                self.assertEqual(result.orbit_paths, {path})
                self.assertFalse(result.full)
        self.assertEqual(self.loads, 0)

    def test_shared_crate_reaches_its_users_in_every_workspace(self):
        result = self.select("conn/crates/conn-state/src/queue.rs")
        self.assertEqual(result.core, {"conn-state", "conn-ffi"})
        self.assertTrue(result.gpui)
        self.assertFalse(result.server)
        # conn-state builds into conn-ffi, so the committed Swift bindings are checked too.
        self.assertEqual(result.jobs(), {"conn-gpui", "conn-ios"})

    def test_server_wire_crate_reaches_core_desktop_server_and_decode_check(self):
        result = self.select("conn/apps/server/crates/conn-ws/src/lib.rs")
        self.assertEqual(result.core, {"conn-state", "conn-ffi"})
        self.assertTrue(result.gpui and result.server and result.server_release)
        # The server's check.sh runs decode-check itself.
        self.assertFalse(result.decode_check)
        self.assertEqual(result.jobs(), {"conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios"})

    def test_dev_edges_are_one_hop(self):
        result = self.select("conn/crates/conn-theme/src/lib.rs")
        self.assertEqual(result.core, {"conn-theme", "conn-testkit", "conn-cache"})
        self.assertFalse(result.gpui)

    def test_standalone_workspaces_win_over_the_server(self):
        result = self.select("conn/apps/server/fixtures/decode-check/src/main.rs")
        self.assertTrue(result.decode_check)
        self.assertFalse(result.server)
        self.assertTrue(self.select("conn/apps/server/fixtures/sessions/a.jsonl").decode_check)

    def test_every_gateway_api_file_reaches_its_users(self):
        # conn-orbit and conn-server use the library by path, and the generator writes that
        # library's checked-in src/. So the shared runtime sources, the generator, its inputs, its
        # tests, prose, manifest and lockfile all reach both clients and the server.
        for path in (f"{API}/src/ops.rs", f"{API}/src/held_session.rs", f"{API}/src/lib.rs",
                     f"{API}/Cargo.toml", f"{API}/src/bin/gen.rs", f"{API}/operations.txt",
                     f"{API}/openapi.source", f"{API}/tests/held_session.rs", f"{API}/tests/pin.rs",
                     f"{API}/README.md", f"{API}/CONTRACT.md", f"{API}/Cargo.lock"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.core, {"conn-orbit", "conn-ffi"})
                self.assertTrue(result.gateway_api and result.server and result.gpui and result.ios)
                self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui", "conn-server-checks",
                                                 "conn-server-ci", "conn-ios"})
                self.assertFalse(result.full or result.unknown)
                self.assertEqual(result.orbit_paths, set())

    def test_the_generators_document_reaches_the_gateway_api_users(self):
        # openapi.source names docs/openapi.json: the generator's third input.
        result = self.select("docs/openapi.json")
        self.assertEqual(result.core, {"conn-orbit", "conn-ffi"})
        self.assertTrue(result.gateway_api and result.server and result.gpui and result.ios)
        self.assertFalse(result.contracts or result.full)
        self.assertEqual(result.orbit_paths, {"docs/openapi.json"})

    def test_docs_beside_a_gateway_api_change_neither_narrow_nor_widen(self):
        alone = self.select(f"{API}/src/bin/gen.rs")
        for docs in ("docs/concepts/x.mdx", "conn/docs/x.md", "contracts/README.md", "monorepo/README.md",
                     "conn/apps/ios/README.md", "conn/apps/server/README.md"):
            with self.subTest(docs):
                mixed = self.select(f"{API}/src/bin/gen.rs", docs)
                self.assertEqual(mixed.jobs(), alone.jobs())
                self.assertEqual(mixed.core, alone.core)
                self.assertTrue(mixed.server and mixed.gpui and mixed.ios and mixed.gateway_api)
                self.assertFalse(mixed.full)
                # The docs alone select no Conn check but their own.
                narrow = self.select(docs)
                self.assertFalse(narrow.server or narrow.gpui or narrow.ios or narrow.core
                                 or narrow.gateway_api or narrow.full, docs)

    def test_schema_edges(self):
        for path in ("contracts/conn-me.json", "contracts/conn-session.json", "contracts/check-gateway-api.sh"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.gateway_api)
                self.assertFalse(result.contracts)
                # The fixtures and the checker are read by the API job's tests only.
                self.assertEqual(result.jobs(), {"conn-checks"})
                self.assertFalse(result.full)

    def test_contracts_workspace_edges(self):
        for path in ("contracts/check_boundaries.py", "contracts/Cargo.toml", "contracts/gateway/v1/x.rs",
                     "contracts/rust-toolchain.toml"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.contracts)
                self.assertFalse(result.gateway_api or result.full)
                self.assertEqual(result.jobs(), {"conn-checks"})
                self.assertTrue(result.conn_jobs()["conn_contracts"])
        self.assertEqual(self.select("contracts/README.md").jobs(), set())
        self.assertTrue(self.select("Cargo.lock").contracts)
        self.assertTrue(everything(self.root, "").contracts)

    def test_the_typescript_contract_runs_its_own_check(self):
        for path in ("contracts/typescript/src/bridge.ts", "contracts/typescript/check.sh",
                     "contracts/typescript/bun.lock", "contracts/typescript/README.md"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.typescript and result.conn_jobs()["conn_typescript"])
                self.assertFalse(result.contracts or result.gateway_api or result.full or result.panels)
                self.assertEqual(result.jobs(), {"conn-checks"})
        self.assertEqual(self.loads, 0)  # no Cargo graph is read for it
        # Its inputs outside its folder: the document it exports and the fixture its tests decode.
        for path in ("docs/openapi.json", "contracts/conn-session.json"):
            self.assertTrue(self.select(path).typescript, path)
        self.assertFalse(self.select("contracts/conn-me.json").typescript)
        self.assertTrue(everything(self.root, "").typescript)

    def test_the_document_sources_run_every_consumer_check(self):
        # The definitions and the offline exporter write docs/openapi.json's derived slots: the
        # contracts job, the Gateway API contract and the TypeScript bridge's check, even for a
        # crate in no product graph (the exporter). Their provenance and the contracts README are
        # prose and select nothing.
        for path in ("contracts/gateway-openapi/src/lib.rs", "contracts/gateway-openapi/check-shape.sh",
                     "contracts/gateway-openapi/Cargo.toml", "contracts/gateway-openapi/tests/assemble.rs",
                     "contracts/gateway-operations/tests/session_contract.rs"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.contracts and result.gateway_api and result.typescript)
                self.assertEqual(result.jobs(), {"conn-checks"})
                self.assertFalse(result.full or result.server_release)
        for path in ("contracts/gateway-openapi/PROVENANCE.md", "contracts/gateway-operations/PROVENANCE.md",
                     "contracts/target-notices/PROVENANCE.md", "contracts/README.md"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.jobs(), set())
                self.assertEqual(result.orbit_paths, {path})
                self.assertFalse(result.full or result.unknown)
        # Only a crate's own top-level PROVENANCE.md is prose; a nested one is still the crate's.
        self.assertTrue(self.select("contracts/gateway-openapi/src/PROVENANCE.md").gateway_api)

    def test_a_contract_crate_include_runs_the_contracts_job(self):
        # A test include runs the contracts job only; a library include also reaches the users.
        tests = self.root / "contracts/exporter/tests"
        tests.mkdir(parents=True)
        (tests / "doc.rs").write_text('const D: &[u8] = include_bytes!("../../../docs/openapi.json");\n')
        (self.root / "contracts/exporter/Cargo.toml").write_text("[package]\n")
        surfaces._INCLUDES.clear()
        self.addCleanup(surfaces._INCLUDES.clear)
        result = self.select("docs/openapi.json")
        self.assertTrue(result.contracts and result.gateway_api)
        self.assertEqual(self.select("contracts/conn-me.json").contracts, False)

    def test_nats_wire_reaches_every_conn_nats_user(self):
        for path in ("crates/proto/src/conn.rs", "crates/gateway-websockets/src/lib.rs"):
            with self.subTest(path):
                result = self.select(path)
                self.assertEqual(result.core, {"conn-orbit", "conn-ffi"})
                self.assertTrue(result.gpui and result.server)
                self.assertIn(path, result.orbit_paths)

    def test_sdk_host_panels_starter_overlay_and_docs(self):
        self.assertTrue(self.select("conn/apps/server/helpers/sdk-host/package-lock.json").server)
        result = self.select("conn/apps/gpui/panels/tasks/src/x.ts")
        self.assertEqual((result.panels, result.bundle, result.gpui), ({"apps/gpui/panels/tasks"}, True, False))
        result = self.select("conn/apps/gpui/panels/nodes-relay/src/x.ts")
        self.assertEqual(result.panels, {"apps/gpui/panels/nodes-relay"})
        for path in ("conn/apps/gpui/panels/bundled-panels.txt", "conn/apps/gpui/scripts/stage-panels.sh"):
            self.assertEqual(self.select(path).panels, set(PANELS))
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
            '    const ICON: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../panels/tasks/icon.svg"));\n'
            '}\n')
        manifest = "conn/apps/gpui/panels/api/conn-panel.json"
        # Changed, deleted (the include still names it) or renamed away (both paths in the diff).
        for paths in ([manifest], [manifest, "conn/apps/gpui/panels/api/conn-panel.renamed.json"]):
            with self.subTest(paths=paths):
                result = self.select(*paths)
                self.assertFalse(result.full)
                self.assertTrue(result.gpui)
                self.assertIn("apps/gpui/panels/api", result.panels)
                self.assertTrue(result.bundle)
                self.assertEqual(result.jobs(), {"conn-gpui", "conn-checks"})
        result = self.select("conn/apps/gpui/panels/tasks/icon.svg")
        self.assertTrue(result.gpui and "apps/gpui/panels/tasks" in result.panels)
        # A panel file no crate includes stays a panel check, without reading the Cargo graphs.
        self.loads = 0
        for path in ("conn/apps/gpui/panels/api/src/main.ts", "conn/apps/gpui/panels/tasks/conn-panel.json"):
            with self.subTest(path):
                result = self.select(path)
                self.assertFalse(result.gpui)
                self.assertEqual(result.jobs(), {"conn-checks"})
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
        self.assertNotIn("tooling", result.jobs())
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

    def test_orbit_macos_app_and_static_php_select_their_checks(self):
        result = self.select("apps/macos/Sources/OrbitCore/Models.swift")
        self.assertEqual(result.jobs(), {"macos-ipc"})
        self.assertFalse(result.full)
        for path in ("tools/static-php/test_build.py", "tools/static-php/definition.json", ".github/workflows/static-php.yml"):
            with self.subTest(path):
                result = self.select(path)
                self.assertIn("tooling", result.jobs())
                self.assertTrue(result.conn_jobs()["static_php"])
                self.assertFalse(result.full)
        # The called workflow is a CI definition: every check, cold.
        self.assertIn(".github/workflows/macos-ipc.yml", surfaces.TRUSTED_PREFIXES)
        result = self.select(".github/workflows/macos-ipc.yml")
        self.assertTrue(result.full and result.macos_ipc and result.static_php)
        mixed = self.select("apps/macos/Tests/OrbitCoreTests/ModelsTests.swift", "tools/static-php/build.py",
                            "conn/apps/server/tools/release/workflows.test.mjs")
        self.assertEqual(mixed.jobs(), {"macos-ipc", "tooling"})
        everything = surfaces.everything(self.root, "all")
        self.assertTrue(everything.macos_ipc and everything.static_php)
        self.assertEqual(everything.jobs(), set(surfaces.CHECK_JOBS) - {"rust", "nats", "macos-agent", "docs", "swamp"})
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
        self.assertTrue(result.gpui and result.server and result.gateway_api)
        result = self.select("conn/apps/server/rust-toolchain.toml")
        self.assertTrue(result.server and result.gateway_api)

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
        for path in (".github/workflows/ci.yml", ".github/workflows/conn-checks.yml",
                     "tools/ci-plan/gate.py", "monorepo/import.json", "monorepo/check.py"):
            with self.subTest(path):
                result = self.select(path)
                self.assertTrue(result.full and result.clean and result.tooling)
                self.assertEqual(result.jobs(), everything(self.root, "").jobs())
        result = self.select(".github/workflows/static-php.yml")
        self.assertEqual((result.jobs(), result.clean), ({"tooling"}, False))

    def test_large_diffs(self):
        # Over 300 paths (GitHub's file list limit) is planned path by path, not truncated.
        docs = {f"conn/docs/page-{i}.mdx" for i in range(450)}
        result = self.select(*docs, "conn/crates/conn-theme/src/lib.rs")
        self.assertFalse(result.full)
        self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui"})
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
                self.assertEqual(result.jobs(), {"conn-ios"})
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
                self.assertEqual(self.select(path).jobs(), {"conn-ios"})
        # A mixed diff (a rename or delete lists both paths) keeps the checked side's selection.
        for paths in (("conn/apps/ios/README.md", "conn/apps/ios/project.yml"),
                      ("conn/apps/ios/docs/features.md", "conn/apps/ios/Conn/Features.swift")):
            with self.subTest(paths=paths):
                self.assertEqual(self.select(*paths).jobs(), {"conn-ios"})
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
        # Beside a trusted input (a mixed diff), every check still runs cold.
        for paths in (("monorepo/README.md", "monorepo/check.py"),
                      ("monorepo/README.md", ".github/workflows/conn-ios-checks.yml"),
                      ("monorepo/README.md", "tools/ci-plan/surfaces.py")):
            with self.subTest(paths=paths):
                result = self.select(*paths)
                self.assertTrue(result.full and result.clean)

    def test_the_prose_patterns_catch_only_the_named_files(self):
        for path in ("conn/apps/ios/README.md", "conn/apps/ios/CHANGES.md", "conn/apps/ios/docs/features.md",
                     "conn/apps/ios/scripts/thread-qa/README.md", "monorepo/README.md"):
            self.assertTrue(surfaces.is_prose(path), path)
        for path in ("conn/apps/ios/docs/sub/x.md", "conn/apps/ios/docs/features.md/x",
                     "conn/apps/ios/README.md/x", "conn/apps/ios/Conn/README.md", "conn/apps/ios/ConnTests/a.md",
                     "conn/apps/ios/scripts/README.md", "conn/apps/ios/scripts/thread-qa/NOTES.md",
                     "conn/apps/ios/scripts/thread-qa/sub/README.md", "conn/apps/ios/README.mdx",
                     "conn/apps/ios/README.MD", "conn/apps/ios/docs/features.mdx", "conn/apps/server/README.md",
                     "conn/apps/iosx/README.md", "monorepo/docs/README.md", "monorepo/README.md.orig",
                     "README.md", "x/monorepo/README.md"):
            self.assertFalse(surfaces.is_prose(path), path)

    def test_conn_ffi_inputs_select_ios_and_dev_only_users_do_not(self):
        self.assertIn("conn-ios", self.select("conn/crates/conn-ffi/src/lib.rs").jobs())
        self.assertIn("conn-ios", self.select("conn/Cargo.lock").jobs())
        self.assertIn("conn-ios", self.select("crates/proto/src/conn.rs").jobs())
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
        self.assertEqual(jobs, set(surfaces.CHECK_JOBS) - {"rust", "nats", "macos-agent", "docs", "swamp"})

    def test_glob_star_does_not_cross_folders(self):
        self.assertTrue(surfaces.match("conn/README.md", "conn/*.md"))
        self.assertFalse(surfaces.match("conn/crates/a/README.md", "conn/*.md"))
        self.assertTrue(surfaces.match("conn/apps/server/.claude/x/y", "conn/apps/*/.claude/**"))
        self.assertFalse(surfaces.match("conn/apps/server/.claude", "conn/apps/*/.claude/**"))


if __name__ == "__main__":
    unittest.main()
