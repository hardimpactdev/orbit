from pathlib import Path
import tempfile
import unittest

import surfaces
from plan import PROOF, Workspace, changed_paths, has_rust_doctests, inline_test_spans, orbit_jobs, outputs, plan, run

NAMES = {
    "orbit-gateway": "crates/gateway",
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
    "orbit-gateway": [("shared", "build"), ("orbit-agent", "dev")],
    "shared": [("macros", "build")],
    "test-support": [("fixture", None)],
    "outer-tests": [("test-support", "dev")],
    PROOF: [("orbit-gateway", None)],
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
                             "targets": [{"doctest": name not in ("orbit-gateway", PROOF)}]})
            nodes.append({"id": name, "deps": [
                {"pkg": dep, "dep_kinds": [{"kind": kind}]} for dep, kind in EDGES.get(name, [])
            ]})
        (root / "crates/gateway/lib.rs").write_text(
            'const OPENAPI: &str = include_str!("../../docs/openapi.json");\n'
            'const INPUT: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../asset.bin"));\n'
        )
        return Workspace(root, {"packages": packages, "workspace_members": list(NAMES),
                                "resolve": {"nodes": nodes}})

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
        self.assertEqual(result.packages, ["macros", "orbit-agent", "orbit-gateway", "shared"])
        self.assertEqual(result.releases, ["orbit-gateway", "orbit-agent"])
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
        self.assertIn("orbit-gateway", result.packages)
        self.assertEqual(result.releases, [])

    def test_openapi_and_cross_crate_includes_are_rust_inputs(self):
        for file in ("docs/openapi.json", "asset.bin"):
            with self.subTest(file=file):
                result = plan(self.workspace, None, {file})
                self.assertEqual(result.packages, ["orbit-gateway"])
                self.assertEqual(result.doctests, [])
                self.assertEqual(result.releases, ["orbit-gateway"])
                self.assertEqual(result.docs, file.startswith("docs/"))

    def test_platform_and_nats_jobs_follow_affected_packages(self):
        for path, macos, nats in (
            ("docs/start.mdx", False, ""),
            ("docs/openapi.json", False, "orbit-gateway"),
            ("crates/shared/src/lib.rs", True, "orbit-agent orbit-gateway"),
            ("crates/agent/tests/local.rs", True, "orbit-agent orbit-gateway"),
            (".github/workflows/ci.yml", True, "orbit-agent orbit-gateway"),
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
                     "docs/flows/task/start.mmd", "conn/docs/flows/remote-subagent.mmd", "conn/docs/flow.js",
                     "conn/docs/sequence-diagram.js", "conn/docs/flow.css", "conn/docs/flows-data.js",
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
        result = plan(self.workspace, None, {"crates/gateway/database/migrations/old.rs"})
        self.assertEqual(result.releases, ["orbit-gateway"])
        result = plan(self.workspace, None, {".config/nextest.toml"})
        self.assertEqual(set(result.packages), NAMES.keys() - {PROOF})
        self.assertEqual(result.releases, [])
        result = plan(self.workspace, None, {"dev/fanout/proof.sh"})
        self.assertTrue(result.proof)
        self.assertEqual(result.packages, [PROOF])
        result = plan(self.workspace, None, {"swamp/proof/gateway/status.cases.yaml"})
        self.assertTrue(result.swamp)
        self.assertEqual(result.packages, [])
        self.assertEqual(result.releases, [])
        result = plan(self.workspace, None, {"docs/openapi.json"})
        self.assertTrue(result.swamp)

    def test_full_runs_every_orbit_check_without_releasing(self):
        result = plan(self.workspace, None, set(), full=True)
        self.assertEqual(set(result.packages), NAMES.keys() - {PROOF})
        self.assertTrue(result.docs and result.swamp)
        self.assertEqual(result.releases, [])

    def test_contract_checkers_and_crates_release_nothing(self):
        for path in ("contracts/check-gateway-api.sh", "contracts/check_boundaries.py",
                     "contracts/target-notices/src/lib.rs", "contracts/gateway/v1.json"):
            with self.subTest(path):
                result = plan(self.workspace, None, {path})
                self.assertEqual(result.packages, [])
                self.assertEqual(result.releases, [])
                self.assertTrue(result.swamp)

    def test_the_typescript_contract_plans_no_orbit_check(self):
        for path in ("contracts/typescript/src/bridge.ts", "contracts/typescript/README.md"):
            with self.subTest(path):
                result = plan(self.workspace, None, {path})
                self.assertEqual((result.packages, result.releases, result.swamp, result.docs), ([], [], False, False))

    def test_contract_prose_plans_swamp_only(self):
        # orbit-gateway-operations is a root member under contracts/; its provenance tests and
        # releases nothing, as the contracts README does not.
        crate = self.root / "head/contracts/gateway-operations"
        crate.mkdir(parents=True)
        (crate / "Cargo.toml").write_text('[package]\nname = "orbit-gateway-operations"\n')
        self.workspace.paths["orbit-gateway-operations"] = "contracts/gateway-operations"
        self.workspace.normal["orbit-gateway-operations"] = {"orbit-gateway"}
        for path in ("contracts/gateway-operations/PROVENANCE.md", "contracts/README.md"):
            with self.subTest(path):
                result = plan(self.workspace, None, {path})
                self.assertEqual((result.packages, result.releases, result.docs), ([], [], False))
                self.assertTrue(result.swamp)
        result = plan(self.workspace, None, {"contracts/gateway-operations/src/lib.rs"})
        self.assertIn("orbit-gateway", result.releases)

    def test_fixtures_in_inline_test_modules_run_tests_without_a_release(self):
        source = self.workspace.root / "crates/gateway/lib.rs"
        source.write_text(source.read_text() + (
            'const SERVED: &str = include_str!("../../contracts/served.json");\n'
            "#[cfg(test)]\n#[allow(dead_code)]\nmod tests {\n"
            '    const BRACE: &str = "}";\n'
            "    // a stray } in a comment\n"
            '    fn f() { let _ = include_str!("../../contracts/conn-me.json"); }\n'
            "}\n"
            'const AFTER: &str = include_str!("../../contracts/after.json");\n'))
        result = plan(self.workspace, None, {"contracts/conn-me.json"})
        self.assertIn("orbit-gateway", result.packages)
        self.assertEqual(result.releases, [])
        for path in ("contracts/served.json", "contracts/after.json"):
            with self.subTest(path):
                self.assertEqual(plan(self.workspace, None, {path}).releases, ["orbit-gateway"])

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
        panels = self.workspace.root / "conn/apps/gpui/panels"
        panels.mkdir(parents=True)
        (panels / "bundled-panels.txt").write_text("")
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
                self.assertFalse(out["gateway_changed"])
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


if __name__ == "__main__":
    unittest.main()

# temporary CI benchmark
