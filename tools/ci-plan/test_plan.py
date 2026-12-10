from pathlib import Path
import tempfile
import unittest

from plan import PROOF, Workspace, changed_paths, plan, run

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

    def test_normal_and_build_edges_propagate_transitively(self):
        result = plan(self.workspace, None, {"crates/macros/src/lib.rs"})
        self.assertEqual(result.packages, ["macros", "orbit-agent", "orbit-gateway", "shared"])
        self.assertEqual(result.releases, ["orbit-gateway", "orbit-agent"])
        self.assertEqual(result.doctests, ["macros", "orbit-agent", "shared"])

    def test_dev_edges_are_only_one_hop_and_never_part_of_releases(self):
        result = plan(self.workspace, None, {"crates/fixture/src/lib.rs"})
        self.assertEqual(result.packages, ["fixture", "orbit-agent", "outer-tests", "test-support"])
        self.assertEqual(result.releases, [])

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

    def test_docs_hud_migrations_config_and_proofs_map_to_their_surfaces(self):
        result = plan(self.workspace, None, {"docs/start.mdx", "apps/hud/src/App.tsx"})
        self.assertTrue(result.docs and result.hud)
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
