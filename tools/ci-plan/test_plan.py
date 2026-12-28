from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import plan as planner
from test_surfaces import documents

import surfaces
from plan import (
    PROOF, Workspace, changed_paths, has_rust_doctests, inline_test_spans,
    nats_shards, orbit_jobs, outputs, plan, run, rust_shards,
)

NAMES = {
    "orbit-hub": "crates/hub",
    "orbit-agent": "crates/agent",
    "shared": "crates/shared",
    "macros": "crates/macros",
    "test-support": "crates/test-support",
    "fixture": "crates/fixture",
    "outer-tests": "crates/outer-tests",
    PROOF: "dev/fanout/slice6",
}
EDGES = {
    "orbit-agent": [("shared", None), ("test-support", "dev")],
    "orbit-hub": [("shared", "build"), ("orbit-agent", "dev")],
    "shared": [("macros", "build")],
    "test-support": [("fixture", None)],
    "outer-tests": [("test-support", "dev")],
    PROOF: [("orbit-hub", None)],
}


class PlannerTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.workspace = self.make_workspace(self.root / "head")

    def make_workspace(self, root, extra_manifest=""):
        root.mkdir()
        (root / "Cargo.toml").write_text('[workspace]\nresolver = "3"\n')
        (root / "Cargo.lock").write_text('version = 4\npackage = []\n')
        packages, nodes = [], []
        for name, folder in NAMES.items():
            package = root / folder
            package.mkdir(parents=True)
            tail = extra_manifest if name == "orbit-agent" else ""
            manifest = package / "Cargo.toml"
            manifest.write_text(f'[package]\nname = "{name}"\n{tail}')
            packages.append({"id": name, "name": name, "version": "0.1.0", "dependencies": [],
                             "manifest_path": str(manifest),
                             "targets": [{"doctest": name not in ("orbit-hub", PROOF)}]})
            nodes.append({"id": name, "deps": [
                {"pkg": dep, "dep_kinds": [{"kind": kind}]} for dep, kind in EDGES.get(name, [])
            ]})
        (root / NAMES["orbit-hub"] / "lib.rs").write_text(
            'const OPENAPI: &str = include_str!("../../docs/openapi.json");\n'
            'const INPUT: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../asset.bin"));\n'
        )
        return Workspace(root, {"packages": packages, "workspace_members": list(NAMES),
                                "resolve": {"nodes": nodes}})

    def test_the_hub_package_releases_under_its_own_name(self):
        self.assertEqual(planner.PLANNER_LAYOUT_VERSION, 1)
        self.assertEqual(planner.RELEASE_PACKAGES["orbit-hub"], "orbit-hub")
        current = self.workspace
        base = self.make_workspace(self.root / "base")
        # Exercise the explicit build-script input without an include_str! selecting it too.
        (current.root / "crates/hub/lib.rs").write_text("")
        with (current.root / "crates/hub/Cargo.toml").open("a") as manifest:
            manifest.write('[dev-dependencies]\ntest-support = "1"\n')
        for path, expected in (
            ("crates/hub/src/main.rs", ["orbit-hub"]),
            ("docs/openapi.json", ["orbit-hub"]),
            ("crates/shared/src/lib.rs", ["orbit-hub", "orbit-agent"]),
            ("crates/hub/tests/api.rs", []),
            ("crates/hub/Cargo.toml", []),
            ("crates/agent/src/main.rs", ["orbit-agent"]),
        ):
            with self.subTest(path=path):
                result = plan(current, base, {path})
                self.assertIn("orbit-hub", result.packages)
                self.assertEqual(result.releases, expected)
                out = outputs(result, surfaces.Selection())
                self.assertEqual(json.loads(out["release_packages"]), planner.RELEASE_PACKAGES)
                self.assertEqual(plan(current, base, {path}, releases_only=True), expected)

        current.packages["orbit-hub"]["version"] = "0.2.0"
        self.assertEqual(plan(current, base, {"Cargo.lock"}).releases, ["orbit-hub"])

    def test_release_only_cli_matches_full_output(self):
        root = self.workspace.root
        (root / "crates/agent/lib.rs").write_text('const SCRIPT: &str = include_str!("../../conn/script.py");')
        base = self.make_workspace(self.root / "base", 'build = "old.rs"\n')

        def archive(command, *, cwd, stdout, check):
            self.assertEqual(command, ["git", "archive", "base"])
            with tarfile.open(fileobj=stdout, mode="w") as tar:
                tar.add(base.root, arcname=".")

        def invoke(args):
            output = io.StringIO()
            with patch("sys.argv", ["plan.py", *args]), redirect_stdout(output):
                planner.main()
            return output.getvalue().splitlines()

        cases = [
            set(), {"docs/guide.mdx"}, {"conn/docs/index.mdx"}, {"tools/ci-plan/test_plan.py"},
            {"crates/hub/src/main.rs"}, {"crates/agent/src/main.rs"}, {"crates/macros/lib.rs"},
            {"conn/script.py"}, {"asset.bin"}, {"docs/openapi.json"}, {"conn/docs/flow.js"},
            {"Cargo.toml"}, {"Cargo.lock"}, {"crates/agent/Cargo.toml"},
            {"deleted/Cargo.toml", "crates/agent/Cargo.toml"}, {".cargo/config.toml"},
            {"scripts/package-orbit-agent-app.sh"}, {"tools/ci-plan/publishing.json"},
            {"crates/agent/tests/foo.rs"}, {"crates/fixture/src/lib.rs"},
        ]
        with patch.object(planner, "run", return_value=str(root).encode()), \
                patch.object(planner, "metadata", side_effect=lambda path: self.workspace if path == root else base), \
                patch.object(surfaces, "load_all_metadata", return_value=documents(root)), \
                patch("subprocess.run", side_effect=archive):
            for paths in cases + [None]:
                args = ["all"] if paths is None else ["--base", "base"]
                with self.subTest(paths=paths), patch.object(planner, "changed_paths", return_value=paths):
                    expected, = [line for line in invoke(args) if line.startswith("releases=")]
                    with patch.object(surfaces, "select", side_effect=AssertionError), \
                            patch.object(planner, "rust_shards", side_effect=AssertionError):
                        self.assertEqual(invoke(["--releases-only", *args]), [expected])
            self.assertEqual(invoke(["--releases-only", "--paths", "conn/script.py"]),
                             ['releases=["orbit-agent"]'])

    def test_release_paths_follow_the_selector_even_at_the_large_diff_boundary(self):
        paths = {"conn/docs/flow.js", "tools/ci-plan/test_plan.py", "docs/index.mdx",
                 "conn/apps/server/helpers/sdk-host/package-lock.json"}
        for limit in (len(paths), len(paths) - 1):
            with patch.object(surfaces, "LARGE_DIFF", limit):
                self.assertEqual(planner.release_paths(self.workspace.root, paths),
                                 surfaces.select(paths, self.workspace.root).orbit_paths)

    def test_release_only_skips_metadata_for_empty_orbit_diff_and_never_scans_doctests(self):
        with patch.object(planner, "metadata", return_value=self.workspace) as metadata, \
                patch.object(planner, "has_rust_doctests", side_effect=AssertionError):
            for paths in (set(), {"conn/docs/index.mdx"}, {"tools/ci-plan/test_plan.py"}):
                self.assertEqual(planner.releases_only(self.workspace.root, paths, "base"), [])
            metadata.assert_not_called()
            self.assertEqual(planner.releases_only(self.workspace.root, {"crates/shared/lib.rs"}),
                             ["orbit-hub", "orbit-agent"])
            metadata.assert_called_once_with(self.workspace.root)

    def test_the_core_yaml_nightly_updater_selects_only_its_check(self):
        """The updater's sources and the files they include select its feature-enabled clippy and tests
        only: no package, release, NATS or macOS job. Library changes stay conservative and select it too."""
        from unittest.mock import patch
        with patch.dict(NAMES, {"orbit-core-yaml": "crates/core-yaml"}), \
                patch.dict(EDGES, {"orbit-agent": EDGES["orbit-agent"] + [("orbit-core-yaml", None)]}):
            workspace = self.make_workspace(self.root / "nightly")
        nightly = workspace.root / "crates/core-yaml/src/bin/nightly"
        nightly.mkdir(parents=True)
        (nightly / "main.rs").write_text('const RECIPE: &str = include_str!("recipe.json");\n')
        for changed in ({"crates/core-yaml/src/bin/nightly/main.rs"}, {"crates/core-yaml/src/bin/nightly/recipe.json"},
                        {"crates/core-yaml/src/bin/nightly/new_module.rs"}):
            with self.subTest(changed=changed):
                result = plan(workspace, None, changed)
                self.assertEqual((result.packages, result.releases, result.nightly), ([], [], True))
                self.assertEqual(orbit_jobs(result), {"rust", "rust-clippy"})
                self.assertFalse(result.outputs()["rust"])
        library = plan(workspace, None, {"crates/core-yaml/src/lib.rs"})
        self.assertTrue(library.nightly)
        self.assertTrue({"orbit-core-yaml", "orbit-agent"} <= set(library.packages))
        self.assertIn("orbit-agent", library.releases)
        self.assertEqual(orbit_jobs(library), {"rust", "rust-clippy", "nats", "macos-agent"})
        mixed = plan(workspace, None, {"crates/core-yaml/src/bin/nightly/main.rs", "crates/macros/src/lib.rs"})
        self.assertTrue(mixed.nightly)
        self.assertNotIn("orbit-core-yaml", mixed.packages)
        self.assertFalse(plan(workspace, None, {"crates/macros/src/lib.rs"}).nightly)
        self.assertTrue(plan(workspace, None, set(), full=True).nightly)
        self.assertTrue(plan(workspace, None, {"Cargo.lock"}).nightly)

    def test_normal_and_build_edges_propagate_transitively(self):
        result = plan(self.workspace, None, {"crates/macros/src/lib.rs"})
        self.assertEqual(result.packages, ["macros", "orbit-agent", "orbit-hub", "shared"])
        self.assertEqual(result.releases, ["orbit-hub", "orbit-agent"])
        self.assertEqual(result.doctests, ["macros", "orbit-agent", "shared"])

    def test_dev_edges_are_only_one_hop_and_never_part_of_releases(self):
        result = plan(self.workspace, None, {"crates/fixture/src/lib.rs"})
        self.assertEqual(result.packages, ["fixture", "orbit-agent", "outer-tests", "test-support"])
        self.assertEqual(result.releases, [])

    def test_a_file_under_node_runs_the_agent_tests_and_releases_nothing(self):
        for path in ("node/foo.sh", "node/scripts/setup", "node/systemd/x.service"):
            with self.subTest(path=path):
                result = plan(self.workspace, None, {path})
                self.assertIn("orbit-agent", result.packages)
                self.assertEqual(result.releases, [])
                self.assertFalse(result.docs)
        for path in ("node/README.md", "node/notes.md"):
            with self.subTest(path=path):
                result = plan(self.workspace, None, {path})
                self.assertEqual(result.packages, [])
                self.assertEqual(result.releases, [])
                self.assertFalse(result.docs)

    def test_dev_only_manifest_edits_do_not_release(self):
        base = self.make_workspace(self.root / "base", '[target."cfg(unix)".dev-dependencies]\nfoo = "1"\n')
        result = plan(self.workspace, base, {"crates/agent/Cargo.toml", "Cargo.lock"})
        self.assertIn("orbit-agent", result.packages)
        self.assertIn("orbit-hub", result.packages)
        self.assertEqual(result.releases, [])

    def test_openapi_and_cross_crate_includes_are_rust_inputs(self):
        for file in ("docs/openapi.json", "asset.bin"):
            with self.subTest(file=file):
                result = plan(self.workspace, None, {file})
                self.assertEqual(result.packages, ["orbit-hub"])
                self.assertEqual(result.doctests, [])
                self.assertEqual(result.releases, ["orbit-hub"])
                self.assertEqual(result.docs, file.startswith("docs/"))

    def test_platform_and_nats_jobs_follow_affected_packages(self):
        for path, macos, nats in (
            ("docs/start.mdx", False, ""),
            ("docs/openapi.json", False, "orbit-hub"),
            ("crates/shared/src/lib.rs", True, "orbit-agent orbit-hub"),
            ("crates/agent/tests/local.rs", True, "orbit-agent orbit-hub"),
            (".github/workflows/ci.yml", True, "orbit-agent orbit-hub"),
        ):
            with self.subTest(path=path):
                result = plan(self.workspace, None, {path})
                outputs = result.outputs()
                self.assertEqual(outputs["macos_agent"], macos)
                self.assertEqual(outputs["nats_packages"], nats)
                if path.endswith("ci.yml"):
                    self.assertTrue(result.docs)

    def test_shared_renderer_and_its_corpus_select_docs(self):
        for path in ("tools/sequence-diagram/src/parser.ts", "tools/sequence-diagram/src/flow.css",
                     "tools/sequence-diagram/build.mjs", "tools/sequence-diagram/test/renderer.test.mjs",
                     "tools/sequence-diagram/test/conn-site.test.mjs", "docs/sequence-diagram.js",
                     "docs/flows/task/start.mmd", "docs/flows-data/task/start.js", "conn/docs/flows/remote-subagent.mmd", "conn/docs/flow.js",
                     "conn/docs/sequence-diagram.js", "conn/docs/flow.css", "conn/docs/flows-data/remote-subagent.js",
                     "conn/docs/index.mdx"):
            with self.subTest(path=path):
                selection = surfaces.select({path}, self.root)
                result = plan(self.workspace, None, selection.orbit_paths, bool(selection.full))
                expected = {"conn-checks"} if path.startswith("conn/") else set()
                if not path.endswith(".mdx"):
                    expected.add("docs")
                self.assertEqual(orbit_jobs(result) | selection.jobs(), expected)
                self.assertEqual(result.releases, [])

    def test_docs_migrations_config_and_proofs_map_to_their_surfaces(self):
        result = plan(self.workspace, None, {"docs/start.mdx"})
        self.assertTrue(result.docs)
        self.assertEqual(result.packages, [])
        self.assertEqual(result.releases, [])
        result = plan(self.workspace, None, {"crates/hub/database/migrations/old.rs"})
        self.assertEqual(result.releases, ["orbit-hub"])
        result = plan(self.workspace, None, {".config/nextest.toml"})
        self.assertEqual(set(result.packages), NAMES.keys() - {PROOF})
        self.assertEqual(result.releases, [])
        result = plan(self.workspace, None, {"dev/fanout/proof.sh"})
        self.assertTrue(result.proof)
        self.assertEqual(result.packages, [PROOF])
        # A fixture of the live proofs reaches no crate. The Agent's own is a test file: it releases nothing.
        result = plan(self.workspace, None, {"proofs/fixtures/php-bridge/laravel-app/composer.lock"})
        self.assertEqual((result.packages, result.releases, result.docs), ([], [], False))
        # The chart check reads which charts the proofs name.
        result = plan(self.workspace, None, {"proofs/run.ts"})
        self.assertEqual((result.packages, result.releases, result.docs), ([], [], True))
        result = plan(self.workspace, None, {"crates/agent/tests/fixtures/rollout_conn_server.py"})
        self.assertIn("orbit-agent", result.packages)
        self.assertEqual(result.releases, [])

    def test_full_runs_every_orbit_check_without_releasing(self):
        result = plan(self.workspace, None, set(), full=True)
        self.assertEqual(set(result.packages), NAMES.keys() - {PROOF})
        self.assertTrue(result.docs)
        self.assertEqual(result.releases, [])

    def test_contract_checkers_and_crates_release_nothing(self):
        for path in ("contracts/check-hub-api.sh", "contracts/check_boundaries.py",
                     "contracts/target-notices/src/lib.rs", "contracts/hub/v1.json"):
            with self.subTest(path):
                result = plan(self.workspace, None, {path})
                self.assertEqual(result.packages, [])
                self.assertEqual(result.releases, [])

    def test_the_typescript_contract_plans_no_orbit_check(self):
        for path in ("contracts/typescript/src/bridge.ts", "contracts/typescript/README.md"):
            with self.subTest(path):
                result = plan(self.workspace, None, {path})
                self.assertEqual((result.packages, result.releases, result.docs), ([], [], False))

    def test_contract_prose_plans_no_orbit_check(self):
        # orbit-hub-shared-operations is a root member under contracts/; its provenance tests and
        # releases nothing, as the contracts README does not.
        crate = self.root / "head/contracts/hub-shared-operations"
        crate.mkdir(parents=True)
        (crate / "Cargo.toml").write_text('[package]\nname = "orbit-hub-shared-operations"\n')
        self.workspace.paths["orbit-hub-shared-operations"] = "contracts/hub-shared-operations"
        self.workspace.normal["orbit-hub-shared-operations"] = {"orbit-hub"}
        for path in ("contracts/hub-shared-operations/PROVENANCE.md", "contracts/README.md"):
            with self.subTest(path):
                result = plan(self.workspace, None, {path})
                self.assertEqual((result.packages, result.releases, result.docs), ([], [], False))
        result = plan(self.workspace, None, {"contracts/hub-shared-operations/src/lib.rs"})
        self.assertIn("orbit-hub", result.releases)

    def test_fixtures_in_inline_test_modules_run_tests_without_a_release(self):
        source = self.workspace.root / "crates/hub/lib.rs"
        source.write_text(source.read_text() + (
            'const SERVED: &str = include_str!("../../contracts/served.json");\n'
            "#[cfg(test)]\n#[allow(dead_code)]\nmod tests {\n"
            '    const BRACE: &str = "}";\n'
            "    // a stray } in a comment\n"
            '    fn f() { let _ = include_str!("../../contracts/conn-me.json"); }\n'
            "}\n"
            'const AFTER: &str = include_str!("../../contracts/after.json");\n'))
        result = plan(self.workspace, None, {"contracts/conn-me.json"})
        self.assertIn("orbit-hub", result.packages)
        self.assertEqual(result.releases, [])
        for path in ("contracts/served.json", "contracts/after.json"):
            with self.subTest(path):
                self.assertEqual(plan(self.workspace, None, {path}).releases, ["orbit-hub"])

    def test_inline_test_spans_skip_braces_in_literals_and_refuse_unbalanced_modules(self):
        text = '#[cfg(test)]\nmod tests {\n    const S: &str = r#"}{"#;\n    const C: char = \'}\';\n}\nfn after() {}\n'
        (span,) = inline_test_spans(text)
        self.assertEqual(text[span[1]:span[1] + 2], "}\n")
        self.assertLess(span[1], text.index("fn after"))
        self.assertEqual(inline_test_spans("#[cfg(test)]\nmod tests {\n    fn f() {\n"), [])

    def test_outputs_name_only_known_jobs_and_digest_the_plan(self):
        orbit = plan(self.workspace, None, {"docs/start.mdx"})
        conn = surfaces.Selection(conn_docs=True)
        first = outputs(orbit, conn)
        self.assertEqual(first["selected"], '["conn-checks","docs","lint"]')
        self.assertRegex(first["plan_digest"], r"^[0-9a-f]{16}$")
        self.assertEqual(first["plan_digest"], outputs(orbit, conn)["plan_digest"])
        conn.overlay = True
        self.assertNotEqual(first["plan_digest"], outputs(orbit, conn)["plan_digest"])

    def test_has_rust_doctests_distinguishes_rust_blocks_from_non_rust_fences(self):
        crate = self.workspace.root / "crates/shared/src"
        crate.mkdir(parents=True, exist_ok=True)
        lib = crate / "lib.rs"
        # Non-Rust fences (with closing ```) must not trigger doctests.
        lib.write_text("/// ```sh\n/// echo hi\n/// ```\n//! ```text\n//! note\n//! ```\npub fn f() {}\n")
        self.assertFalse(has_rust_doctests(self.workspace.root, "crates/shared"))
        # Plain, rust, and no_run fences all compile under cargo test --doc.
        for snippet in (
            "/// ```\n/// assert_eq!(1, 1);\n/// ```\npub fn f() {}\n",
            "/// ```rust\n/// let x = 1;\n/// ```\npub fn f() {}\n",
            "/// ```no_run\n/// let x = 1;\n/// ```\npub fn f() {}\n",
            '#[doc = include_str!("../README.md")]\npub fn f() {}\n',
            "/// Example:\n///\n///     let x = 1;\npub fn f() {}\n",
        ):
            with self.subTest(snippet=snippet[:24]):
                lib.write_text(snippet)
                self.assertTrue(has_rust_doctests(self.workspace.root, "crates/shared"))
        # Ignored fences do not run or compile.
        lib.write_text("/// ```ignore\n/// nope()\n/// ```\npub fn f() {}\n")
        self.assertFalse(has_rust_doctests(self.workspace.root, "crates/shared"))

    def test_conn_scripts_included_by_orbit_agent_trigger_agent_tests_macos_and_release(self):
        agent_macos = self.workspace.root / "crates/agent/src/macos"
        agent_macos.mkdir(parents=True)
        (agent_macos / "embed.rs").write_text(
            'const IOS: &[u8] = include_bytes!("../../../../conn/apps/ios/scripts/ios_release.py");\n'
            'const MINI: &[u8] = include_bytes!("../../../../conn/apps/gpui/scripts/mini_sign_chromium_runtime.py");\n'
            '#[cfg(test)]\nmod tests {\n'
            '    const FIX: &str = include_str!("../../../../conn/apps/ios/scripts/test_fixture.json");\n'
            '}\n'
        )
        (self.workspace.root / "conn/apps/gpui/panels").mkdir(parents=True)
        surfaces._ORBIT_INCLUDES.clear()
        self.addCleanup(surfaces._ORBIT_INCLUDES.clear)

        for path in ("conn/apps/ios/scripts/ios_release.py", "conn/apps/gpui/scripts/mini_sign_chromium_runtime.py"):
            with self.subTest(path=path):
                sel = surfaces.select({path}, self.workspace.root)
                self.assertEqual(sel.orbit_paths, {path})
                result = plan(self.workspace, None, sel.orbit_paths, bool(sel.full))
                out = outputs(result, sel)
                self.assertIn("orbit-agent", result.packages)
                self.assertEqual(result.releases, ["orbit-agent"])
                self.assertTrue(out["agent_changed"])
                self.assertTrue(out["macos_agent"])
                self.assertIn("orbit-agent", out["nats_packages"])
                self.assertFalse(out["hub_changed"])
                selected = set(out["selected"].strip("[]").replace('"', "").split(","))
                self.assertTrue({"rust", "nats", "macos-agent"} <= selected)

        # Test-only include under #[cfg(test)] runs orbit-agent tests without releasing.
        sel_test = surfaces.select({"conn/apps/ios/scripts/test_fixture.json"}, self.workspace.root)
        self.assertEqual(sel_test.orbit_paths, {"conn/apps/ios/scripts/test_fixture.json"})
        res_test = plan(self.workspace, None, sel_test.orbit_paths, bool(sel_test.full))
        self.assertIn("orbit-agent", res_test.packages)
        self.assertEqual(res_test.releases, [])

        # Unembedded conn script leaves Orbit completely unaffected.
        sel_other = surfaces.select({"conn/apps/ios/scripts/check_project.py"}, self.workspace.root)
        self.assertEqual(sel_other.orbit_paths, set())
        res_other = plan(self.workspace, None, sel_other.orbit_paths, bool(sel_other.full))
        self.assertEqual((res_other.packages, res_other.releases), ([], []))

    def dns_workspace(self, folder):
        """The real shape: orbit-vpn-zone reaches the Hub, the agent and orbit-dns, which links nothing else."""
        from unittest.mock import patch
        with patch.dict(NAMES, {"orbit-dns": "crates/dns", "orbit-vpn-zone": "crates/vpn-zone"}), \
                patch.dict(EDGES, {
                    "orbit-dns": [("orbit-vpn-zone", None)],
                    "orbit-agent": EDGES["orbit-agent"] + [("orbit-vpn-zone", None)],
                    "orbit-hub": EDGES["orbit-hub"] + [("orbit-vpn-zone", None)],
                }):
            return self.make_workspace(self.root / folder)

    def test_orbit_dns_releases_on_its_own_and_with_the_shared_zone(self):
        workspace = self.dns_workspace("dns")
        for path, releases in (
            ("crates/dns/src/server.rs", ["orbit-dns"]),
            ("crates/vpn-zone/src/lib.rs", ["orbit-hub", "orbit-agent", "orbit-dns"]),
            ("crates/agent/src/main.rs", ["orbit-agent"]),
            ("crates/hub/src/main.rs", ["orbit-hub"]),
            ("crates/dns/tests/standalone.rs", []),
        ):
            with self.subTest(path=path):
                result = plan(workspace, None, {path})
                out = result.outputs()
                self.assertEqual(result.releases, releases)
                self.assertEqual(out["dns_changed"], "orbit-dns" in releases)
                self.assertEqual(out["agent_changed"], "orbit-agent" in releases)
                self.assertEqual(out["hub_changed"], "orbit-hub" in releases)
                self.assertNotIn("orbit-dns", out["nats_packages"].split())
                if path.startswith("crates/dns/"):
                    self.assertEqual(result.packages, ["orbit-dns"])
                    self.assertFalse(out["macos_agent"])
                    self.assertEqual(out["nats_packages"], "")
                    self.assertEqual([s["id"] for s in rust_shards(result.packages, [], False)], ["crates"])

    def test_orbit_bus_releases_on_its_own(self):
        from unittest.mock import patch
        with patch.dict(NAMES, {"orbit-bus": "crates/orbit-bus"}), patch.dict(EDGES, {"orbit-bus": []}):
            workspace = self.make_workspace(self.root / "bus")
        for path, releases in (
            ("crates/orbit-bus/src/broker.rs", ["orbit-bus"]),
            ("crates/orbit-bus/tests/bus/binary.rs", []),
            ("crates/hub/src/main.rs", ["orbit-hub"]),
        ):
            with self.subTest(path=path):
                result = plan(workspace, None, {path})
                out = result.outputs()
                self.assertEqual(result.releases, releases)
                self.assertEqual(out["bus_changed"], "orbit-bus" in releases)
                self.assertFalse(out["dns_changed"])
                self.assertNotIn("orbit-bus", out["nats_packages"].split())

    def test_a_server_without_nats_tests_who_runs_it_in_tests_but_not_against_nats(self):
        """The Hub's tests run a real `orbit-bus`. A change of it tests the Hub again, releases the server alone and
        starts no live NATS job. Any other way to the Hub in the same change does start one."""
        from unittest.mock import patch
        edges = {"orbit-bus": [], "orbit-hub": EDGES["orbit-hub"] + [("orbit-bus", "dev")]}
        with patch.dict(NAMES, {"orbit-bus": "crates/orbit-bus"}), patch.dict(EDGES, edges):
            workspace = self.make_workspace(self.root / "bus-tests")
        server = "crates/orbit-bus/src/broker.rs"
        result = plan(workspace, None, {server})
        self.assertEqual((result.packages, result.releases), (["orbit-bus", "orbit-hub"], ["orbit-bus"]))
        self.assertEqual((result.outputs()["nats_packages"], result.outputs()["nats_shards"]), ("", "[]"))
        self.assertEqual(orbit_jobs(result), {"rust", "rust-clippy"})
        for path in ("crates/hub/src/main.rs", "crates/shared/lib.rs", "crates/agent/src/main.rs"):
            with self.subTest(path=path):
                both = plan(workspace, None, {server, path})
                self.assertIn("orbit-hub", both.outputs()["nats_packages"].split())
                self.assertIn("nats", orbit_jobs(both))

    def test_the_change_that_introduces_a_binary_compares_nothing_with_base(self):
        base = self.make_workspace(self.root / "base")
        current = self.dns_workspace("head-dns")
        changed = {"Cargo.lock", "crates/dns/Cargo.toml", "crates/dns/src/main.rs", "crates/vpn-zone/Cargo.toml"}
        result = plan(current, base, changed)
        self.assertIn("orbit-dns", result.releases)
        self.assertTrue(result.outputs()["dns_changed"])
        # And the change that removes it: the base has it, the current tree does not.
        self.assertNotIn("orbit-dns", plan(base, current, {"Cargo.lock"}).releases)

    def test_diff_reports_both_rename_paths_and_deletions(self):
        repo = self.root / "repo"
        repo.mkdir()

        def git(*args):
            return run("git", "-c", "user.name=CI", "-c", "user.email=ci@example.test", *args, cwd=repo)

        git("init", "--quiet")
        (repo / "old file").write_text("rename")
        (repo / "gone").write_text("delete")
        git("add", ".")
        git("commit", "--quiet", "-m", "base")
        git("mv", "old file", "new file")
        git("rm", "--quiet", "gone")
        git("commit", "--quiet", "-m", "move")
        self.assertEqual(changed_paths(repo, "HEAD^"), {"old file", "new file", "gone"})

    def test_rust_and_nats_shards_cover_every_package_and_doctest_without_gaps(self):
        # Full workspace: the Hub splits HUB_SHARDS ways with only hub-1 saving cache; agent, ext & crates separate.
        pkgs = [
            "orbit-agent", "orbit-firewall", "orbit-ext-tasks", "orbit-hub",
            "orbit-hub-core", "orbit-new-crate",
        ]
        docs = ["orbit-agent", "orbit-ext-tasks", "orbit-hub", "orbit-new-crate"]
        shards = rust_shards(pkgs, docs, nightly=True)
        self.assertEqual(
            [s["id"] for s in shards],
            [*(f"hub-{idx}" for idx in range(1, planner.HUB_SHARDS + 1)), "agent", "ext", "crates"],
        )
        by_id = {s["id"]: s for s in shards}
        self.assertEqual(planner.HUB_SHARDS, 4)
        for idx in range(1, planner.HUB_SHARDS + 1):
            shard = by_id[f"hub-{idx}"]
            self.assertEqual(shard["partition"], f"slice:{idx}/{planner.HUB_SHARDS}")
            self.assertEqual(shard["save_cache"], idx == 1)
            self.assertEqual(shard["cache_key"], "hub")
            self.assertEqual(shard["doctests"], "orbit-hub" if idx == 1 else "")
        self.assertEqual(by_id["agent"]["packages"], "orbit-agent orbit-firewall")
        self.assertEqual(by_id["ext"]["packages"], "orbit-ext-tasks")
        self.assertEqual(by_id["ext"]["doctests"], "orbit-ext-tasks")
        self.assertEqual(by_id["crates"]["packages"], "orbit-hub-core orbit-new-crate")
        self.assertTrue(by_id["crates"]["nightly"])
        # Union of non-duplicate packages and doctests matches input exactly.
        covered_pkgs = set()
        covered_docs = []
        for s in shards:
            covered_pkgs.update(s["packages"].split())
            covered_docs.extend(s["doctests"].split())
        self.assertEqual(covered_pkgs, set(pkgs))
        self.assertEqual(sorted(covered_docs), sorted(docs))

        # Single-crate PR only spawns 1 shard (no wasted VMs).
        self.assertEqual([s["id"] for s in rust_shards(["orbit-new-crate"], [], nightly=False)], ["crates"])
        self.assertEqual([s["id"] for s in rust_shards(["orbit-agent"], ["orbit-agent"], nightly=False)], ["agent"])
        self.assertEqual([s["id"] for s in rust_shards(["orbit-ext-tasks"], [], nightly=False)], ["ext"])
        # Nightly-only PR spawns 1 crates shard with empty packages and nightly=True.
        nightly_only = rust_shards([], [], nightly=True)
        self.assertEqual(len(nightly_only), 1)
        self.assertEqual((nightly_only[0]["id"], nightly_only[0]["packages"], nightly_only[0]["nightly"]),
                         ("crates", "", True))

    def test_nats_packages_covers_every_live_nats_test_in_workspace(self):
        repo_root = Path(__file__).resolve().parents[2]
        crates_dir = repo_root / "crates"
        declared = set()
        for manifest in sorted(crates_dir.glob("*/Cargo.toml")):
            crate_dir = manifest.parent
            has_live_nats = any(
                "fn live_nats_" in rs.read_text(errors="ignore")
                for rs in crate_dir.rglob("*.rs")
            )
            if not has_live_nats:
                continue
            name = planner.read_toml(manifest)["package"]["name"]
            declared.add(name)
        self.assertIn("orbit-proto", declared)
        missing = declared - planner.NATS_PACKAGES
        self.assertEqual(missing, set(), f"Workspace crates with live_nats_ tests missing from NATS_PACKAGES: {sorted(missing)}")
        sharded = {
            pkg
            for shard in nats_shards(sorted(declared))
            for pkg in shard["packages"].split()
        }
        self.assertEqual(sharded, declared)
        self.assertEqual(rust_shards([], [], nightly=False), [])

        # NATS splits into core, agent-bin, and hub-bin, emitting only non-empty shards.
        n_full = nats_shards(["orbit-agent", "orbit-hub", "orbit-hub-core", "orbit-hub-projects", "other"])
        self.assertEqual(n_full, [
            {"id": "core", "packages": "orbit-hub-core orbit-hub-projects"},
            {"id": "agent-bin", "packages": "orbit-agent"},
            {"id": "hub-bin", "packages": "orbit-hub"},
        ])
        self.assertEqual(nats_shards(["orbit-agent"]), [{"id": "agent-bin", "packages": "orbit-agent"}])
        self.assertEqual(nats_shards(["orbit-hub"]), [{"id": "hub-bin", "packages": "orbit-hub"}])
        self.assertEqual(nats_shards(["orbit-hub-core"]), [{"id": "core", "packages": "orbit-hub-core"}])
        self.assertEqual(nats_shards(["orbit-new-crate"]), [])


if __name__ == "__main__":
    unittest.main()
