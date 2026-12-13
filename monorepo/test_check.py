"""check.py's local steps and the shared selector on the real repository. Needs `cargo metadata`
in every Cargo workspace (no build), so it runs where the toolchains are installed: CI's tooling
job and agents' machines. tools/ci-plan's own tests use fake graphs."""

import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check  # noqa: E402
from check import ROOT, surfaces  # noqa: E402

GRAPHS = surfaces.load_graphs(ROOT)


def select(*paths):
    return surfaces.select(set(paths), ROOT, GRAPHS)


def selected(*paths):
    steps, info = check.plan(list(paths))
    return {(s.group, s.label) for s in steps}, info


def tracked():
    return set(subprocess.run(["git", "-C", str(ROOT), "ls-files", "-z"], check=True,
                              capture_output=True, text=True).stdout.split("\0")) - {""}


class StrictRun(unittest.TestCase):
    """`run --strict`, the task check's mode: no silent pass."""

    def run_steps(self, steps, strict=True):
        import contextlib
        import io
        import json as _json
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            report = Path(directory) / "report.json"
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = check.run_steps(steps, str(report), strict)
            results = _json.loads(report.read_text())["steps"] if report.exists() else []
        return code, out.getvalue(), [(r["step"], r["result"]) for r in results]

    def step(self, label, argv=("true",), needs="", kind="tool"):
        return check.Step("t", label, ".", list(argv), {}, needs, kind)

    def test_an_empty_selection_fails(self):
        code, out, _ = self.run_steps([])
        self.assertEqual(code, 1)
        self.assertIn("the selection has no check step", out)

    def test_a_missing_tool_fails_and_platform_and_live_steps_are_inapplicable(self):
        steps = [self.step("ran"), self.step("mac", needs="macos", kind="platform"),
                 self.step("nats", needs="nats-server (ORBIT_TEST_NATS_SERVER)", kind="live"),
                 self.step("lint", needs="actionlint")]
        code, out, results = self.run_steps(steps)
        self.assertEqual(code, 1)
        self.assertEqual(results, [("ran", "passed"), ("mac", "inapplicable"), ("nats", "inapplicable"),
                                   ("lint", "failed")])
        self.assertIn("INAPPLICABLE (platform)  [t] mac", out)
        self.assertIn("1 passed, 2 inapplicable (platform or live), 1 failed", out)
        code, _, results = self.run_steps(steps[:3])
        self.assertEqual(code, 0)

    def test_a_program_missing_at_run_time_fails(self):
        for argv in (("no-such-tool-for-check-py",), ("monorepo/no-such-script.sh",)):
            with self.subTest(argv=argv):
                code, out, results = self.run_steps([self.step("x", argv)])
                self.assertEqual((code, results), (1, [("x", "failed")]), out)
                self.assertIn(f"missing {argv[0]}", out)

    def test_no_executed_step_fails(self):
        code, out, _ = self.run_steps([self.step("mac", needs="macos", kind="platform")])
        self.assertEqual(code, 1)
        self.assertIn("no check step ran", out)

    def test_the_interactive_run_is_unchanged(self):
        steps = [self.step("ran"), self.step("lint", needs="actionlint")]
        code, out, results = self.run_steps(steps, strict=False)
        self.assertEqual(code, 0)
        self.assertEqual(results, [("ran", "passed"), ("lint", "skipped")])
        self.assertIn("2 of 2 steps passed or skipped; 0 failed", out)
        self.assertEqual(self.run_steps([], strict=False)[0], 0)

    def overlay_step(self):
        steps, _ = check.plan(["conn/apps/gpui/crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs"])
        (step,) = [s for s in steps if s.label == "annotation overlay browser test"]
        return step

    def test_strict_overlay_runs_the_required_runner(self):
        from unittest.mock import patch
        with patch.dict(os.environ, {"CONN_OVERLAY_TEST_CHROME": "/opt/browser/chrome"}):
            step = self.overlay_step()
        # Interactive: the plain suite, which skips without a browser. Strict: CI's required runner.
        self.assertEqual(step.argv[:2], ["node", "--test"])
        self.assertEqual(step.strict_argv, ["crates/conn-panel-browser/run-overlay-browser-tests.sh", "/opt/browser/chrome"])
        with patch.dict(os.environ, {"CONN_OVERLAY_TEST_CHROME": ""}), patch.object(check, "IS_MAC", False), \
                patch.object(check.shutil, "which", lambda name, path=None: None):
            self.assertEqual(check.overlay_browser(), "")

    def test_strict_overlay_fails_without_a_browser_or_with_skipped_or_no_cases(self):
        import tempfile
        from unittest.mock import patch
        if not check.shutil.which("node"):
            self.skipTest("needs node")
        with patch.object(check, "overlay_browser", lambda: ""):
            step = self.overlay_step()
        # Strict with no browser: the real runner refuses before it starts node or any browser.
        self.assertEqual(self.run_steps([step])[0], 1)
        runner = step.strict_argv[0]
        # The real suite never runs here (it would use any Chrome it finds): a stub that skips stands in
        # for it, so interactive vs strict dispatch is deterministic on every machine.
        self.assertEqual(step.argv, ["node", "--test", "crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs"])
        with tempfile.TemporaryDirectory() as directory:
            stub = Path(directory) / "skipping.test.mjs"
            stub.write_text('import test from "node:test";\ntest("needs a browser", { skip: "no browser" }, () => {});\n')
            case = check.Step(step.group, step.label, step.cwd, ["node", "--test", str(stub)], strict_argv=[runner, "", str(stub)])
            # Interactively the skipping suite passes, as before; strictly it is refused.
            self.assertEqual(self.run_steps([case], strict=False)[2], [(step.label, "passed")])
            self.assertEqual(self.run_steps([case])[2], [(step.label, "failed")])
        with tempfile.TemporaryDirectory() as directory:
            for name, body in (("skipped", 'test("needs a browser", { skip: "none" }, () => {});'), ("empty", "")):
                with self.subTest(name):
                    suite = Path(directory) / f"{name}.test.mjs"
                    suite.write_text(f'import test from "node:test";\n{body}\n')
                    case = check.Step(step.group, step.label, step.cwd, step.argv, strict_argv=[runner, "/bin/true", str(suite)])
                    self.assertEqual(self.run_steps([case])[2], [(step.label, "failed")])

    def test_every_needs_is_classified(self):
        steps, _ = check.plan(["Cargo.lock", "conn/apps/ios/project.yml", "conn/Cargo.lock", "crates/proto/src/lib.rs"])
        kinds = {(s.label, s.needs, s.kind) for s in steps if s.needs}
        for label, needs, kind in kinds:
            with self.subTest(label):
                expected = "live" if needs.startswith("nats-server") else (
                    "platform" if "mac" in needs.lower() or needs.startswith("linux") else "tool")
                self.assertEqual(kind, expected, needs)

    def test_a_missing_cargo_fails_planning_clearly(self):
        run = subprocess.run([sys.executable, "-I", str(ROOT / "monorepo/check.py"), "run", "--strict", "--paths",
                              "README.md"],
                             capture_output=True, text=True, env={"HOME": os.environ.get("HOME", "/"), "PATH": "/usr/bin:/bin"})
        if any((Path(d) / "cargo").exists() for d in ("/usr/bin", "/bin")):
            self.skipTest("cargo is a system binary here")
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn("cannot plan the checks: missing cargo", run.stdout)
        self.assertNotIn("Traceback", run.stderr)

    def test_the_musl_production_build_is_linux_only(self):
        from unittest.mock import patch
        for linux, expected in ((False, ("linux (x86_64 musl production build)", "platform")), (True, None)):
            with self.subTest(linux=linux), patch.object(check, "IS_LINUX", linux):
                steps, _ = check.plan(["conn/apps/server/Cargo.toml"])
                (musl,) = [s for s in steps if s.label == "musl release build"]
                if expected:
                    self.assertEqual((musl.needs, musl.kind), expected)
                else:
                    self.assertIn(musl.needs, ("", "musl-gcc"))
                    self.assertEqual(musl.kind, "tool")

    def test_orbit_and_contract_steps_follow_the_platform(self):
        """On Linux, Orbit's cargo goes through dev/cargo.sh (build slots) and the Gateway contract checker runs.
        On a Mac, Orbit's checks run with the native cargo, never the Linux slot wrapper, and the checker (Linux
        only, as CI runs it) is inapplicable; macOS-only steps still run there."""
        from unittest.mock import patch
        paths = ["crates/agent/src/lib.rs", "docs/openapi.json"]
        for linux, mac in ((True, False), (False, True)):
            with self.subTest(linux=linux), patch.object(check, "IS_LINUX", linux), patch.object(check, "IS_MAC", mac), \
                    patch.dict(os.environ, {"ORBIT_TEST_NATS_SERVER": "/bin/true"}):
                steps, _ = check.plan(paths)
                orbit = [s for s in steps if s.group == "orbit" and s.label in ("clippy", "test", "live NATS tests")]
                self.assertEqual(len(orbit), 3)
                for s in orbit:
                    self.assertEqual(s.argv[0], "dev/cargo.sh" if linux else "cargo", s.label)
                    self.assertEqual(s.needs, "")
                (checker,) = [s for s in steps if s.argv == ["contracts/check-gateway-api.sh"]]
                self.assertEqual((checker.needs == "", checker.kind), (linux, "platform"))
                drift = [s for s in steps if s.label == "operations against docs/openapi.json"]
                self.assertEqual([s.needs for s in drift], [""])
                (agent_mac,) = [s for s in steps if s.label == "macOS agent tests"]
                self.assertEqual(agent_mac.needs == "", mac)
                self.assertFalse(any("dev/cargo.sh" in s.argv for s in steps if not linux))

    def test_the_command_refuses_an_empty_or_unreadable_range(self):
        for diff, message in (("HEAD..HEAD", "nothing to check"), ("refs/heads/no-such..HEAD", "cannot read")):
            with self.subTest(diff=diff):
                run = subprocess.run([sys.executable, str(ROOT / "monorepo/check.py"), "run", "--strict", "--diff", diff],
                                     capture_output=True, text=True)
                self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                self.assertIn(message, run.stdout)


class ProseOnlyChanges(unittest.TestCase):
    """The exempt prose selects no CI job; a change of only that prose runs its own offline link
    check, so `run --strict` (the task check) passes it, and nothing else gains a step from it."""

    # Exempt prose by pattern that no tree has: the check's deleted-file branch, whatever the real
    # docs are. The tracked prose, if any, is checked too, so a real delete or rename is fine.
    FIXTURES = ["conn/apps/ios/ZZ-TEST-FIXTURE-ABSENT.md", "conn/apps/ios/docs/zz-test-fixture-absent.md"]

    def setUp(self):
        for path in self.FIXTURES:
            self.assertTrue(surfaces.is_prose(path) and not (ROOT / path).exists(), path)
        self.tracked_prose = sorted(p for p in tracked() if surfaces.is_prose(p))

    def cli(self, *args):
        return subprocess.run([sys.executable, "-I", str(ROOT / "monorepo/check.py"), *args],
                              cwd=ROOT, capture_output=True, text=True)

    def test_strict_runs_pass_for_each_prose_file_and_together(self):
        for paths in ([p] for p in self.FIXTURES + self.tracked_prose):
            with self.subTest(paths=paths):
                run = self.cli("run", "--strict", "--paths", *paths)
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                self.assertIn("PASS  [prose] links in the changed prose", run.stdout)
                self.assertIn("1 passed, 0 inapplicable (platform or live), 0 failed", run.stdout)
        run = self.cli("run", "--strict", "--paths", *self.FIXTURES, *self.tracked_prose)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)

    def test_agent_instructions_beside_prose_are_checked_with_it(self):
        fixture = self.FIXTURES[0]
        for paths in ([fixture, "AGENTS.md"], [fixture, "conn/AGENTS.md"],
                      [fixture, "AGENTS.md", "AGENTS.orbit.md", "conn/AGENTS.md"]):
            with self.subTest(paths=paths):
                run = self.cli("run", "--strict", "--paths", *paths)
                self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
                self.assertIn(f"{len(paths)} prose path(s), 0 problem(s)", run.stdout)
                self.assertIn("1 passed, 0 inapplicable (platform or live), 0 failed", run.stdout)
        # Alone, the instructions are unchanged: no step, so a strict run fails.
        for path in ("AGENTS.md", "conn/AGENTS.md"):
            with self.subTest(path):
                run = self.cli("run", "--strict", "--paths", path)
                self.assertEqual(run.returncode, 1, run.stdout)
                self.assertIn("FAIL  the selection has no check step", run.stdout)
                self.assertEqual(self.cli("prose", path).returncode, 2)

    def test_other_changes_gain_no_prose_step(self):
        for paths in (["AGENTS.md"], ["conn/AGENTS.md", "AGENTS.orbit.md"], ["conn/README.md"],
                      ["monorepo/README.md", "CLAUDE.md"], ["monorepo/README.md", "conn/CLAUDE.md"],
                      ["monorepo/README.md", "AGENTS.md", "newtop/x"],
                      ["monorepo/README.md", "AGENTS.md", "apps/macos/Sources/x.swift"],
                      ["conn/apps/ios/docs/features.md", "conn/apps/ios/Conn/features.md", "AGENTS.md"],
                      ["conn/apps/ios/README.md", "conn/apps/server/README.md"],
                      ["conn/apps/ios/README.md", "apps/macos/Sources/x.swift"],
                      ["conn/apps/ios/README.md", "conn/apps/ios/project.yml"],
                      ["conn/apps/ios/docs/sub/x.md"], ["conn/apps/ios/Conn/README.md"]):
            with self.subTest(paths=paths):
                steps, _ = check.plan(paths)
                self.assertNotIn("prose", {s.group for s in steps})
        # Empty, and prose beside another inert file, still fail strict runs.
        for paths in (["AGENTS.md"], ["monorepo/README.md", "CLAUDE.md"]):
            with self.subTest(paths=paths):
                run = self.cli("run", "--strict", "--paths", *paths)
                self.assertEqual(run.returncode, 1, run.stdout)
                self.assertIn("FAIL  the selection has no check step", run.stdout)
        # Beside a step that cannot run here, prose does not make a strict run pass.
        if not check.IS_MAC:
            for extra in ([], ["AGENTS.md"]):
                run = self.cli("run", "--strict", "--paths", "conn/apps/ios/README.md", "apps/macos/Sources/x.swift", *extra)
                self.assertEqual(run.returncode, 1, run.stdout)
                self.assertIn("no check step ran", run.stdout)

    def test_trusted_and_ios_inputs_keep_their_checks(self):
        steps, info = check.plan(["monorepo/README.md", "monorepo/check.py"])
        self.assertTrue(info["full"])
        self.assertNotIn("prose", {s.group for s in steps})
        steps, _ = check.plan(["conn/apps/ios/README.md", "conn/apps/ios/project.yml"])
        self.assertEqual({s.group for s in steps}, {"conn-ios"})

    def test_the_prose_command_refuses_other_paths(self):
        for paths in ([], ["README.md"], ["conn/apps/ios/docs/sub/x.md"], ["monorepo/README.md", "monorepo/check.py"],
                      ["AGENTS.md"], ["AGENTS.md", "conn/AGENTS.md"], ["monorepo/README.md", "CLAUDE.md"]):
            with self.subTest(paths=paths):
                run = self.cli("prose", *paths)
                self.assertEqual(run.returncode, 2, run.stdout)
                self.assertIn("not exempt prose", run.stdout)

    def test_broken_links_conflicts_and_links_to_a_deleted_file_fail(self):
        import tempfile
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            ios = root / "conn/apps/ios"
            (ios / "docs").mkdir(parents=True)
            (ios / "README.md").write_text("[ok](docs/features.md) [web](https://x.invalid) [a](#b)\n"
                                           "```\n[code](missing.md)\n```\n")
            (ios / "docs/features.md").write_text("[up](../README.md#x)\n")
            (root / "monorepo").mkdir()
            (root / "monorepo/README.md").write_text("[gone](../conn/apps/ios/scripts/thread-qa/README.md)\n")
            subprocess.run(["git", "-C", str(root), "add", "-A"], check=True)
            with patch.object(check, "ROOT", root):
                self.assertEqual(check.cmd_prose(["conn/apps/ios/README.md", "conn/apps/ios/docs/features.md"]), 0)
                # Deleted, and still linked from tracked Markdown.
                self.assertEqual(check.cmd_prose(["conn/apps/ios/scripts/thread-qa/README.md"]), 1)
                self.assertEqual(check.cmd_prose(["monorepo/README.md"]), 1)  # its link is broken
                (ios / "docs/features.md").write_text("[missing](nope.md)\n")
                self.assertEqual(check.cmd_prose(["conn/apps/ios/docs/features.md"]), 1)
                (ios / "docs/features.md").write_text("[out](../../../../../outside.md)\n")
                self.assertEqual(check.cmd_prose(["conn/apps/ios/docs/features.md"]), 1)
                (ios / "docs/features.md").write_text("<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\n")
                self.assertEqual(check.cmd_prose(["conn/apps/ios/docs/features.md"]), 1)


class SelectorOnRealGraphs(unittest.TestCase):
    def test_the_products_share_no_path_dependency(self):
        # Conn reaches outside conn/ only into the neutral contracts/ workspace.
        shared = set()
        for key in surfaces.CONN_WORKSPACES:
            for folder in GRAPHS.packages[key.key]:
                self.assertTrue(folder.startswith(("conn/", "contracts/")), folder)
                if folder.startswith("contracts/"):
                    shared.add(folder)
        self.assertEqual(shared, {"contracts/target-notices"})
        orbit = check.ci_plan.metadata(ROOT)
        self.assertTrue(all(not path.startswith(("conn", "contracts")) for path in orbit.paths.values()))

    def test_contracts_on_the_real_graphs(self):
        # A contract crate reaches its users through the real conn-server graph, runs the
        # contracts workspace and the boundary check, and releases nothing.
        result = select("contracts/target-notices/src/lib.rs")
        self.assertTrue(result.contracts and result.server and result.server_release)
        self.assertEqual(result.jobs(), {"conn-checks", "conn-server-checks", "conn-server-ci"})
        self.assertFalse(result.gpui or result.core or result.gateway_api)
        # Fixtures and the API checker run the Gateway API contract only.
        for path in ("contracts/conn-me.json", "contracts/realtime-auth.json", "contracts/check-gateway-api.sh"):
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.gateway_api)
                self.assertFalse(result.contracts or result.server)
                self.assertEqual(result.jobs(), {"conn-checks"})
        # The boundary check and its tests run the contracts job only.
        for path in ("contracts/check_boundaries.py", "contracts/test_check_boundaries.py", "contracts/Cargo.lock"):
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.contracts)
                self.assertEqual(result.jobs(), {"conn-checks"})
        # Any workspace manifest or lockfile runs the boundary check.
        for path in ("Cargo.lock", "conn/Cargo.toml", "conn/apps/server/Cargo.lock", "conn/apps/gpui/Cargo.toml"):
            with self.subTest(path):
                self.assertTrue(select(path).contracts)
        self.assertEqual(select("contracts/README.md").jobs(), set())
        for paths in (["contracts/target-notices/src/lib.rs"], ["contracts/conn-me.json"],
                      ["contracts/check-gateway-api.sh"], ["contracts/check_boundaries.py"],
                      ["contracts/realtime-auth.json"]):
            with self.subTest(release=paths):
                orbit, _ = check.selection(paths)
                self.assertEqual(orbit.releases, [])
        # The fixtures Orbit's inline test modules include run those crates' tests.
        orbit, _ = check.selection(["contracts/realtime-auth.json"])
        self.assertTrue({"orbit-gateway", "orbit-gateway-core"} <= set(orbit.packages))
        orbit, _ = check.selection(["docs/openapi.json"])
        self.assertIn("orbit-gateway", orbit.releases)

    def test_gateway_api_generator_inputs_and_sources_reach_every_user(self):
        """conn-orbit and conn-server use conn-gateway-api by path, and its generator writes the
        library's checked-in src/. No file of the crate, nor the document the generator reads, may
        narrow to the API job; unrelated docs stay narrow; Orbit's releases stay their own."""
        import re
        api = surfaces.GATEWAY_API
        users = {"conn-checks", "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios"}
        # The core, Desktop and Server graphs each resolve it as a path package used by both clients.
        (api_folder,) = GRAPHS.members["conn-gateway-api"]
        self.assertEqual(api_folder, api)
        for ws in surfaces.PRIMARY:
            self.assertIn(api, GRAPHS.packages[ws], ws)
        self.assertTrue({"conn/crates/conn-orbit", "conn/apps/server/crates/conn-server"} <= GRAPHS.normal[api])
        # The generator's actual inputs: the files gen.rs opens, and the document openapi.source names.
        generator = (ROOT / api / "src/bin/gen.rs").read_text()
        inputs = set(re.findall(r'read_text\(&root\.join\("([^"]+)"\)\)', generator))
        self.assertEqual(inputs, {"openapi.source", "operations.txt"})
        # What it writes is the library its users build.
        outputs = set(re.findall(r'root\.join\("([^"]+)"\)', generator)) - inputs
        self.assertEqual(outputs, {"src/ops.rs", "src/types.rs"})
        named = re.search(r'^document = "([^"]+)"', (ROOT / api / "openapi.source").read_text(), re.M)[1]
        self.assertEqual(os.path.normpath(f"{api}/{named}"), surfaces.GATEWAY_API_DOCUMENT)
        # Every file on disk in the crate (new, untracked sources included), the generator and its inputs.
        files = {str(path.relative_to(ROOT)) for path in (ROOT / api).rglob("*")
                 if path.is_file() and "target" not in path.relative_to(ROOT / api).parts}
        self.assertTrue({f"{api}/src/bin/gen.rs", f"{api}/src/held_session.rs", f"{api}/tests/held_session.rs",
                         *(f"{api}/{name}" for name in inputs)} <= files)
        for path in sorted(files):
            with self.subTest(path):
                result = select(path)
                self.assertEqual(result.jobs(), users)
                self.assertTrue({"conn-orbit", "conn-ffi"} <= result.core)
                self.assertTrue(result.gateway_api and result.server and result.gpui and result.ios)
                self.assertFalse(result.full or result.unknown)
                self.assertEqual(result.orbit_paths, set())
        # So Orbit plans nothing and releases nothing for them (one planner run for all).
        orbit, _ = check.selection(sorted(files))
        self.assertEqual((orbit.packages, orbit.releases), ([], []))
        result = select(surfaces.GATEWAY_API_DOCUMENT)
        self.assertEqual(result.jobs(), users)
        self.assertTrue({"conn-orbit", "conn-ffi"} <= result.core)
        # Orbit's API document releases the Gateway alone, as before: the agent deploys independently.
        orbit, _ = check.selection([surfaces.GATEWAY_API_DOCUMENT])
        self.assertEqual(orbit.releases, ["orbit-gateway"])
        # Unrelated docs keep their own narrow selection, alone and beside the generator.
        docs = ("docs/concepts/fleet-releases.mdx", "conn/docs/README.md", "contracts/README.md",
                "monorepo/README.md", "conn/apps/ios/README.md", "conn/apps/server/README.md")
        for doc in docs:
            with self.subTest(doc):
                self.assertTrue((ROOT / doc).exists(), doc)
                narrow = select(doc)
                self.assertFalse(narrow.core or narrow.gpui or narrow.server or narrow.ios
                                 or narrow.gateway_api or narrow.full, doc)
                self.assertEqual(check.selection([doc])[0].releases, [])
                mixed = select(f"{api}/src/bin/gen.rs", doc)
                self.assertEqual(mixed.jobs(), users | narrow.jobs())
                self.assertEqual(mixed.core, select(f"{api}/src/bin/gen.rs").core)
                self.assertFalse(mixed.full)
                self.assertEqual(check.selection([f"{api}/src/bin/gen.rs", doc])[0].releases, [])

    def test_gateway_api_users_check_it_out(self):
        """Every job its users select builds the crate, so each checkout holds all of it."""
        import yaml

        def checkouts(name):
            workflow = yaml.safe_load((ROOT / ".github/workflows" / name).read_text())
            for job in workflow["jobs"].values():
                for step in job.get("steps", []):
                    if str(step.get("uses", "")).startswith("actions/checkout@"):
                        yield (step.get("with") or {}).get("sparse-checkout")

        api = surfaces.GATEWAY_API
        files = [f"{api}/Cargo.toml", f"{api}/src/lib.rs", f"{api}/src/held_session.rs", f"{api}/src/ops.rs",
                 f"{api}/src/types.rs", f"{api}/src/bin/gen.rs", f"{api}/operations.txt", f"{api}/openapi.source",
                 surfaces.GATEWAY_API_DOCUMENT]
        for name in ("conn-server-checks.yml", "conn-server-ci.yml"):
            for sparse in checkouts(name):
                entries = [e.strip("/") + ("/" if e.endswith("/") else "") for e in sparse.split()]
                needed = files if name == "conn-server-checks.yml" else files[:-1]  # check.sh runs gen --check
                for path in needed:
                    with self.subTest(name, path=path):
                        self.assertTrue(any(path == e or (e.endswith("/") and path.startswith(e))
                                            for e in entries), path)
        # The clients' and the contract's jobs check out the whole tree.
        for name in ("conn-gpui-checks.yml", "conn-ios-checks.yml", "conn-checks.yml"):
            with self.subTest(name):
                self.assertEqual(set(checkouts(name)), {None})

    def test_cross_workspace_users(self):
        result = select("conn/apps/server/crates/conn-ws/src/lib.rs")
        self.assertTrue({"conn-client", "conn-ffi"} <= result.core)
        self.assertTrue(result.gpui and result.server)
        result = select("conn/apps/server/fixtures/decode-check/src/main.rs")
        self.assertEqual(result.jobs(), {"conn-checks"})

    def test_nats_wire_users_are_the_async_nats_dependents(self):
        names = {GRAPHS.members[ws].get(folder) for folder in GRAPHS.nats_users for ws in surfaces.PRIMARY}
        self.assertEqual(names - {None}, {"conn-orbit", "conn-server"})
        result = select("crates/proto/src/conn.rs")
        self.assertTrue({"conn-orbit", "conn-ffi"} <= result.core and result.server and result.gpui)

    def test_every_tracked_file_is_classified_and_together_they_select_the_full_reference(self):
        """Every tracked file outside the CI definitions maps to a known surface (none is unknown),
        and all of them together select exactly what the full reference selects."""
        paths = {p for p in tracked() if not any(
            p == t or (t.endswith("/") and p.startswith(t)) for t in surfaces.TRUSTED_PREFIXES)}
        self.assertGreater(len(paths), surfaces.LARGE_DIFF)
        # Planned in chunks so the large-diff rule does not decide it for us.
        chunks = sorted(paths)
        union = surfaces.Selection()
        for start in range(0, len(chunks), surfaces.LARGE_DIFF):
            part = select(*chunks[start:start + surfaces.LARGE_DIFF])
            self.assertEqual(part.full, [], part.unknown[:5])
            union.core |= part.core
            for name in ("gpui", "server", "server_release", "gateway_api", "panel_starter",
                         "overlay", "conn_docs", "ios", "tooling", "bundle", "macos_ipc", "static_php"):
                setattr(union, name, getattr(union, name) or getattr(part, name))
            union.panels |= part.panels
        reference = surfaces.everything(ROOT, "reference")
        self.assertEqual(union.jobs(), reference.jobs())
        # conn/Cargo.toml is among them, so the core runs as a whole workspace, as in the reference.
        self.assertEqual("" in union.core, "" in reference.core)
        self.assertTrue(set(reference.panels) <= union.panels)
        for name in ("gpui", "server", "server_release", "gateway_api", "panel_starter",
                     "overlay", "conn_docs", "ios", "tooling", "bundle", "macos_ipc", "static_php"):
            self.assertEqual(getattr(union, name), getattr(reference, name), name)

    def test_checkout_attributes_run_every_conn_check_but_not_every_orbit_check(self):
        result = select("conn/.gitattributes")
        self.assertEqual(result.full, [])
        # Orbit's macOS app check is not Conn's: checkout attributes under conn/ do not reach it.
        self.assertEqual(result.jobs(), surfaces.everything(ROOT, "").jobs() - {"tooling", "macos-ipc"})
        self.assertEqual(result.orbit_paths, set())

    def test_more_than_300_real_paths_are_planned_one_by_one(self):
        paths = {p for p in tracked() if p.startswith(("conn/tools/design-labs/", "conn/apps/gpui/panels/"))}
        self.assertGreater(len(paths), 300)
        result = select(*paths)
        self.assertFalse(result.full)
        # Desktop crates include some panel manifests at compile time, so those add its checks.
        self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui"})
        self.assertTrue(set(surfaces.panel_folders(ROOT)) <= result.panels)
        included = set(surfaces.included_by(ROOT))
        self.assertTrue(paths & included)
        self.assertEqual(select(*(paths - included)).jobs(), {"conn-checks"})

    def test_server_checkout_selects_the_server_checks(self):
        """Every file conn-server-checks.yml checks out selects it (was conn-server-checks-paths)."""
        import yaml
        workflow = yaml.safe_load((ROOT / ".github/workflows/conn-server-checks.yml").read_text())
        sparse = workflow["jobs"]["check"]["steps"][0]["with"]["sparse-checkout"]
        for entry in sparse.split():
            path = entry.strip("/")
            if path == ".github/workflows":
                # Every workflow, for the release tools' runner rules: each selects the server checks,
                # every check, or the same suite in tooling.
                for workflow in sorted(p for p in tracked() if p.startswith(".github/workflows/")):
                    with self.subTest(workflow):
                        result = select(workflow)
                        self.assertTrue(result.server or result.full or result.release_tools, workflow)
                continue
            probe = f"{path}/src/lib.rs" if entry.endswith("/") else path
            with self.subTest(entry):
                result = select(probe)
                if path == "docs/openapi.json":
                    # check.sh's `gateway-api --check` reads it; the API job runs the same check.
                    self.assertTrue(result.gateway_api, entry)
                    continue
                self.assertTrue(result.server or result.full, entry)
        for path in ("conn/apps/ios/project.yml", "conn/apps/gpui/panels/api/package.json",
                     "conn/tools/orbit-task-check.sh", "conn/crates/conn-state/src/lib.rs",
                     "conn/apps/gpui/Cargo.toml", "conn/Cargo.lock"):
            with self.subTest(path):
                self.assertFalse(select(path).server, path)


    def test_ios_selection_on_the_real_graphs(self):
        tracked_ios = sorted(p for p in tracked() if p.startswith("conn/apps/ios/"))
        self.assertTrue(any(p.startswith("conn/apps/ios/ConnCore/Generated/") for p in tracked_ios))
        prose = {p for p in tracked_ios if surfaces.is_prose(p)}  # may be empty
        for path in ("conn/apps/ios/README.md", "conn/apps/ios/docs/features.md",
                     "conn/apps/ios/scripts/thread-qa/README.md", "conn/apps/ios/docs/zz-test-fixture-absent.md"):
            with self.subTest(fixture=path):
                self.assertEqual(select(path).jobs(), set())
        for path in tracked_ios:
            with self.subTest(path):
                self.assertEqual(select(path).jobs(), set() if path in prose else {"conn-ios"})
        result = select("conn/crates/conn-ffi/src/lib.rs")
        self.assertTrue({"conn-gpui", "conn-ios"} <= result.jobs())
        # conn-ffi builds from conn-ws, so a server wire change checks the Swift bindings too.
        self.assertIn("conn-ios", select("conn/apps/server/crates/conn-ws/src/lib.rs").jobs())
        self.assertIn("conn-ios", select("crates/proto/src/conn.rs").jobs())
        # Desktop-only and server-only crates do not reach conn-ffi.
        self.assertNotIn("conn-ios", select("conn/apps/gpui/crates/conn-desktop/src/main.rs").jobs())
        self.assertNotIn("conn-ios", select("conn/apps/server/crates/conn-server/src/main.rs").jobs())

    def test_panel_manifests_the_desktop_includes_select_the_desktop_on_the_real_graphs(self):
        includes = surfaces.included_by(ROOT)
        for panel in ("api", "mcp"):
            path = f"conn/apps/gpui/panels/{panel}/conn-panel.json"
            with self.subTest(path):
                self.assertTrue({"conn/apps/gpui/crates/conn-app/src/panels/header.rs",
                                 "conn/apps/gpui/crates/conn-panel-browser/src/addons.rs"} <= includes[path])
                result = select(path)
                self.assertFalse(result.full)
                self.assertTrue(result.gpui)
                self.assertIn(f"apps/gpui/panels/{panel}", result.panels)
                self.assertTrue({"conn-gpui", "conn-checks"} <= result.jobs())
                # Deleted or renamed away: the include still names the old path.
                renamed = select(path, f"conn/apps/gpui/panels/{panel}/conn-panel.old.json")
                self.assertTrue(renamed.gpui and {"conn-gpui", "conn-checks"} <= renamed.jobs())
        # A panel's TypeScript no crate includes stays panel-only.
        ts = next(p for p in tracked() if p.startswith("conn/apps/gpui/panels/api/") and p.endswith(".ts"))
        result = select(ts)
        self.assertFalse(result.gpui)
        self.assertEqual(result.jobs(), {"conn-checks"})

    def test_overlay_runner_and_suite_select_the_required_browser_run(self):
        for path in ("conn/apps/gpui/crates/conn-panel-browser/run-overlay-browser-tests.sh",
                     "conn/apps/gpui/crates/conn-panel-browser/src/overlay_browser_runner.test.mjs",
                     "conn/apps/gpui/crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs",
                     "conn/apps/gpui/crates/conn-panel-browser/assets/annotation-overlay/inject.js"):
            with self.subTest(path):
                self.assertTrue((ROOT / path).exists(), path)
                result = select(path)
                self.assertFalse(result.full)
                self.assertTrue(result.overlay)
                self.assertIn("conn-checks", result.jobs())
                orbit, _ = check.selection([path])
                self.assertEqual(orbit.releases, [])
        steps, _ = check.plan(["conn/apps/gpui/crates/conn-panel-browser/run-overlay-browser-tests.sh"])
        labels = {s.label for s in steps if s.group == "conn-desktop-node"}
        self.assertEqual(labels, {"overlay runner regression tests", "annotation overlay browser test"})

    def test_the_whole_import_as_a_main_push_publishes_only_after_the_reviewed_opt_in(self):
        """The import range from the Orbit pin, planned for real, then ci.yml's release jobs and
        Required checks simulated for a main push: with builds-main off nothing builds, and with the
        checked-in switch (on, Orbit's existing main builds) both Orbit binaries build and publish."""
        import json as _json
        import tempfile
        from unittest.mock import patch
        import publishing
        import test_publishing
        plan = check.ci_plan
        base = _json.loads((ROOT / "monorepo/import.json").read_text())["orbit"]["commit"]
        changed = plan.changed_paths(ROOT, base)
        self.assertGreater(len(changed), surfaces.LARGE_DIFF)
        orbit, selection = plan.plan_paths(ROOT, changed, base)
        # The planner still describes what the import would release.
        self.assertEqual(orbit.releases, ["orbit-gateway", "orbit-agent"])
        self.assertTrue(selection.full and selection.clean)
        with tempfile.TemporaryDirectory() as directory:
            switches = Path(directory) / "publishing.json"
            switches.write_text(_json.dumps(dict.fromkeys(publishing.PUBLISHERS, False)))
            with patch.object(publishing, "FILE", switches):
                off = plan.outputs(orbit, selection)
        self.assertIs(off["publish"], False)
        needs = test_publishing.simulate_ci(off)
        self.assertEqual({job: needs[job]["result"] for job in test_publishing.gate.RELEASE_JOBS},
                         dict.fromkeys(test_publishing.gate.RELEASE_JOBS, "skipped"))
        self.assertEqual(test_publishing.required(needs, off), [])
        # Every selected check must still have passed: a skipped one fails Required checks.
        broken = dict(needs, rust={"result": "skipped"})
        self.assertIn("rust: selected but skipped", test_publishing.required(broken, off))
        on = plan.outputs(orbit, selection)
        self.assertIs(on["publish"], True)
        self.assertNotEqual(on["plan_digest"], off["plan_digest"])
        needs = test_publishing.simulate_ci(on)
        self.assertEqual({job: needs[job]["result"] for job in test_publishing.gate.RELEASE_JOBS},
                         dict.fromkeys(test_publishing.gate.RELEASE_JOBS, "success"))
        self.assertEqual(test_publishing.required(needs, on), [])

    def test_main_pushes_build_orbit_binaries_only_when_they_change(self):
        """Real graphs, the checked-in switch and ci.yml's release conditions: a main push builds and
        publishes the Orbit binaries it changed, and a Conn-only or docs-only push builds nothing."""
        import test_publishing
        plan = check.ci_plan
        jobs = test_publishing.gate.RELEASE_JOBS
        for path, built in (("crates/gateway/src/main.rs", {"release-binaries", "publish"}),
                            ("crates/agent/src/lib.rs", set(jobs)),
                            ("conn/apps/server/crates/conn-app-db/build.rs", set()), ("docs/concepts/fleet-releases.mdx", set())):
            with self.subTest(path):
                out = plan.outputs(*plan.plan_paths(ROOT, {path}, "HEAD"))
                self.assertIs(out["publish"], True)
                needs = test_publishing.simulate_ci(out)
                self.assertEqual({job for job in jobs if needs[job]["result"] == "success"}, built)
                self.assertEqual(test_publishing.required(needs, out), [])

    def test_release_tool_changes_run_only_the_release_tool_suite(self):
        """The real delta of the hosted-runner fix (two release-tool tests) plans the release-tool suite
        and nothing of the server, core, Desktop or iPhone; a server crate runs check.sh, which carries
        the suite. The step fails when a test fails or node is missing."""
        import tempfile
        paths = ["conn/apps/server/tools/release/sign-macos.test.mjs", "conn/apps/server/tools/release/workflows.test.mjs"]
        steps, _ = check.plan(paths)
        self.assertEqual([(s.group, s.label) for s in steps], [("conn-server-release-tools", "release tools")])
        (suite,) = steps
        tests = sorted(p.name for p in (ROOT / "conn/apps/server/tools/release").glob("*.test.mjs"))
        self.assertEqual(suite.argv, ["node", "--test", *(f"tools/release/{t}" for t in tests)])
        self.assertIn("tools/release/workflows.test.mjs", suite.argv)
        self.assertEqual(select(*paths).jobs(), {"tooling"})
        self.assertTrue(select(*paths).conn_jobs()["conn_release_tools"])
        mixed, _ = check.plan([*paths, "conn/apps/server/crates/conn-server/src/lib.rs"])
        labels = {(s.group, s.label) for s in mixed}
        self.assertIn(("conn-server", "tools/check.sh --group rust"), labels)
        self.assertNotIn(("conn-server-release-tools", "release tools"), labels)
        with tempfile.TemporaryDirectory() as directory:
            failing = Path(directory) / "failing.test.mjs"
            failing.write_text('import test from "node:test";\ntest("fails", () => { throw new Error("no"); });\n')
            broken = check.Step(suite.group, suite.label, suite.cwd, ["node", "--test", str(failing)])
            if check.shutil.which("node"):
                self.assertEqual(StrictRun.run_steps(self, [broken])[2], [("release tools", "failed")])
            missing = check.Step(suite.group, suite.label, suite.cwd, ["node-missing-for-check-py", "--test", str(failing)])
            self.assertEqual(StrictRun.run_steps(self, [missing])[2], [("release tools", "failed")])

    def test_swift_ipc_static_php_and_the_nightly_updater_plan_their_checks(self):
        """Real graphs: each path plans its own check, locally as in CI, and nothing unrelated."""
        def labels(*paths):
            steps, _ = check.plan(list(paths))
            return {(s.group, s.label) for s in steps}, steps
        found, steps = labels("apps/macos/Sources/OrbitCore/Models.swift")
        self.assertEqual(found, {("orbit-macos", "OrbitCore IPC tests and onboarding state")})
        self.assertEqual(steps[0].argv, ["apps/macos/scripts/test-ipc.sh"])
        self.assertEqual(steps[0].kind, "platform")
        self.assertEqual(select("apps/macos/Sources/OrbitCore/Models.swift").jobs(), {"macos-ipc"})
        found, _ = labels("tools/static-php/test_build.py")
        self.assertEqual(found, {("static-php", "pins name their definition"), ("static-php", "build and proof script tests")})
        found, steps = labels("crates/core-yaml/src/bin/nightly/main.rs")
        self.assertEqual(found, {("orbit-core-yaml-nightly", "clippy"), ("orbit-core-yaml-nightly", "test")})
        self.assertTrue(all("--features" in s.argv and "core-yaml-nightly" in s.argv and "run" not in s.argv for s in steps))
        orbit, selection = check.ci_plan.plan_paths(ROOT, {"crates/core-yaml/src/bin/nightly/main.rs"})
        out = check.ci_plan.outputs(orbit, selection)
        self.assertEqual((json.loads(out["selected"]), out["releases"], out["nats_packages"], out["macos_agent"]),
                         (["rust"], "[]", "", False))
        # The library stays conservative (its dependents and both binaries) and runs the updater's check.
        orbit, selection = check.ci_plan.plan_paths(ROOT, {"crates/core-yaml/src/lib.rs"})
        out = check.ci_plan.outputs(orbit, selection)
        self.assertTrue(out["core_yaml_nightly"] and out["macos_agent"])
        self.assertEqual(json.loads(out["releases"]), ["orbit-gateway", "orbit-agent"])
        # Mixed: each check once.
        found, _ = labels("apps/macos/Tests/OrbitCoreTests/ModelsTests.swift", "tools/static-php/build.py",
                          "crates/core-yaml/src/bin/nightly/tests.rs")
        self.assertEqual({g for g, _ in found}, {"orbit-macos", "static-php", "orbit-core-yaml-nightly"})

    def test_the_root_t3_json_offers_conns_actions_in_conn(self):
        """Conn Desktop reads t3.json only at the opened root. The combined repository's root offers Conn's two
        actions, run from conn/ (its toolchain and .cargo/config.toml), and keeps Orbit's project identity: no
        project-level iconPath. conn/t3.json stays as it is for a checkout opened at conn/."""
        import json as _json
        conn = _json.loads((ROOT / "conn/t3.json").read_text())
        root = _json.loads((ROOT / "t3.json").read_text())
        self.assertNotIn("iconPath", root)
        self.assertEqual(set(root), {"scripts"})
        self.assertEqual(conn["iconPath"], "apps/gpui/crates/conn-assets/assets/icons/brand/conn-mark.svg")
        self.assertTrue((ROOT / "conn" / conn["iconPath"]).is_file())
        self.assertEqual([(s["name"], s["icon"]) for s in root["scripts"]],
                         [(s["name"], s["icon"]) for s in conn["scripts"]])
        self.assertEqual([s["command"] for s in root["scripts"]],
                         [f"cd conn && {s['command']}" for s in conn["scripts"]])
        self.assertEqual([set(s) for s in root["scripts"]], [set(s) for s in conn["scripts"]])
        self.assertTrue(os.access(ROOT / "conn/apps/server/tools/check.sh", os.X_OK))
        for path in ("t3.json", "conn/t3.json"):
            with self.subTest(path):
                result = select(path)
                self.assertFalse(result.full)
                self.assertTrue(result.tooling)
        # Conn's parser test includes conn/t3.json, so it also checks the shared core.
        self.assertIn("conn-state", select("conn/t3.json").core)

    def test_the_prose_exemptions_are_no_checks_input(self):
        """monorepo/README.md and the iPhone app's standalone prose select nothing, so nothing may
        read them: no Xcode target or project file, no compile-time include, no CI definition or
        check script, and neither docs site."""
        # Every tracked file the patterns match, whatever they are now; none at all is fine.
        prose = sorted(p for p in tracked() if surfaces.is_prose(p))
        ios = ROOT / "conn/apps/ios"
        import yaml
        spec = yaml.safe_load((ios / "project.yml").read_text())
        sources = {(s["path"] if isinstance(s, dict) else s) for target in spec["targets"].values()
                   for s in (target.get("sources") or [])}
        project = (ios / "Conn.xcodeproj/project.pbxproj").read_text()
        self.assertNotIn(".md", project)
        workspace = check.ci_plan.metadata(ROOT)
        # Check definitions and scripts that could open one. The selector and these tests name them
        # to exempt them, check.py names the iPhone README only in a comment, and thread-qa's lab
        # only in an error message (asserted below).
        readers = [p for p in tracked() if p.startswith((".github/", "monorepo/", "tools/ci-plan/",
                                                         "conn/apps/ios/scripts/", "contracts/"))
                   and not p.endswith(".md") and p not in {
                       "tools/ci-plan/surfaces.py", "tools/ci-plan/test_surfaces.py",
                       "monorepo/check.py", "monorepo/test_check.py", "conn/apps/ios/scripts/thread-qa/lab.py"}]
        site = [(ROOT / "docs/docs.json").read_text(), (ROOT / "conn/docs/docs.json").read_text()]
        for path in prose:
            with self.subTest(path):
                self.assertEqual(select(path).jobs(), set())
                orbit, sel = check.selection([path])
                self.assertEqual((orbit.releases, orbit.docs, sel.full, sel.clean), ([], False, [], False))
                if path.startswith("conn/apps/ios/"):
                    rel = path.removeprefix("conn/apps/ios/")
                    self.assertFalse(any(rel == s or rel.startswith(s.rstrip("/") + "/") for s in sources), rel)
                # Compile-time includes in Conn's and Orbit's Rust, as the planner reads them.
                self.assertNotIn(path, surfaces.included_by(ROOT))
                self.assertEqual(workspace.includes({path})[:2], (set(), set()))
                for file in readers:
                    self.assertNotIn(path, (ROOT / file).read_text(errors="replace"), file)
                for document in site:
                    self.assertNotIn(path.removesuffix(".md"), document)
        # thread-qa's lab names its README only in an error message; it reads no file by that name.
        lab = ios / "scripts/thread-qa/lab.py"
        if lab.exists():
            self.assertNotIn('"README.md"', lab.read_text())

    def test_conn_only_and_docs_only_changes_release_nothing(self):
        for paths in (["conn/apps/ios/project.yml"], ["conn/crates/conn-ffi/src/lib.rs"],
                      ["conn/docs/index.mdx"], ["docs/index.mdx"], [".github/workflows/conn-ios-checks.yml"]):
            with self.subTest(paths=paths):
                orbit, _ = check.selection(paths)
                self.assertEqual(orbit.releases, [])


class LocalSteps(unittest.TestCase):
    def test_orbit_crate_runs_orbit_cargo_only(self):
        steps, info = selected("crates/agent-tools/src/release.rs")
        self.assertIn("orbit-agent-tools", info["orbit_packages"])
        self.assertIn(("orbit", "test"), steps)
        self.assertFalse(any(g.startswith("conn") for g, _ in steps))
        self.assertFalse(any(j.startswith("conn") for j in info["jobs"]))

    def test_shared_conn_crate_checks_its_users(self):
        steps, info = check.plan(["conn/crates/conn-state/src/queue.rs"])
        self.assertIn("conn-ffi", info["conn_core"])
        groups = {s.group: s for s in steps if s.label == "test"}
        self.assertEqual(set(groups), {"conn-core", "conn-desktop"})
        self.assertEqual(groups["conn-desktop"].needs, "" if check.IS_MAC else "macos")

    def test_a_generator_input_runs_the_contract_and_the_libraries_users(self):
        # conn-gateway-api is its own workspace, but the generator writes the library that
        # conn-orbit and conn-server build: an input change runs the contract and their checks.
        steps, info = selected("conn/apps/server/crates/conn-gateway-api/operations.txt")
        self.assertIn(("api-contract", "contracts/check-gateway-api.sh (served document to generated client, negatives)"), steps)
        self.assertIn(("api-contract", "operations against docs/openapi.json"), steps)
        self.assertTrue({"conn-checks", "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios"}
                        <= set(info["jobs"]), info["jobs"])
        step = next(s for s in check.plan(["conn/apps/server/crates/conn-gateway-api/operations.txt"])[0]
                    if s.label.startswith("contracts/check-gateway-api.sh"))
        # The local run keeps the negative proofs; hosted CI passes --no-negative.
        self.assertEqual((step.cwd, step.argv), (".", ["contracts/check-gateway-api.sh"]))

    def test_mixed_api_change_selects_both_products(self):
        steps, info = selected("docs/openapi.json", "conn/apps/server/crates/conn-gateway-api/openapi.source")
        groups = {g for g, _ in steps}
        self.assertTrue({"orbit-docs", "orbit-swamp", "api-contract", "orbit"} <= groups)

    def test_panel_change_builds_that_panel_and_the_bundle(self):
        steps, info = selected("conn/apps/gpui/panels/tasks/src/lib/omega.ts")
        self.assertEqual(info["panels"], ["apps/gpui/panels/tasks"])
        self.assertIn(("conn-panels", "stage bundled panels"), steps)

    def test_panel_scripts_find_the_pinned_bun_first(self):
        os.environ["CONN_BUN"] = "/opt/bun-pinned/bin/bun"
        try:
            steps, _ = check.plan(["conn/apps/gpui/panels/tasks/src/lib/omega.ts"])
        finally:
            del os.environ["CONN_BUN"]
        test = next(s for s in steps if s.label.endswith(": test"))
        self.assertTrue(test.env["PATH"].startswith("/opt/bun-pinned/bin" + os.pathsep))

    def test_workspace_file_selects_the_whole_workspace(self):
        steps, info = selected("conn/Cargo.lock")
        self.assertEqual(info["conn_core"], ["<workspace>"])
        steps, info = selected("conn/apps/server/Cargo.lock")
        self.assertIn(("conn-server", "tools/check.sh --group rust"), steps)

    def test_docs_only_change_runs_no_cargo(self):
        steps, info = selected("conn/docs/index.mdx", "docs/index.mdx")
        self.assertEqual({g for g, _ in steps}, {"conn-docs", "orbit-docs"})
        self.assertEqual(info["orbit_releases"], [])


class VerifyImport(unittest.TestCase):
    """verify-import on small repositories that hold no Conn commit, history or tag: only the
    snapshot's trees. Each negative control breaks one property of the snapshot."""

    def setUp(self):
        import tempfile
        self.repo = Path(tempfile.mkdtemp())
        self.addCleanup(__import__("shutil").rmtree, self.repo)
        self.env = {"PATH": os.environ["PATH"], "HOME": str(self.repo), "GIT_CONFIG_NOSYSTEM": "1",
                    "GIT_CONFIG_GLOBAL": os.devnull, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
                    "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}
        self.git("init", "-q", "-b", "main")
        self.pin = self.commit(self.tree(a="1"))                       # the original Orbit pin
        self.base = self.commit(self.tree(a="2"), self.pin)            # the snapshot's Orbit base
        self.conn = self.tree(x="conn")                                 # Conn's pinned tree, no commit
        self.snapshot = self.commit(self.tree(a="2", conn=self.conn), self.base)
        self.head = self.commit(self.tree(a="3", conn=self.tree(x="later")), self.snapshot)
        self.git("update-ref", "HEAD", self.head)

    def git(self, *args, stdin=None):
        return subprocess.run(["git", "-C", str(self.repo), *args], input=stdin, env=self.env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def tree(self, **entries):
        lines = []
        for name, value in entries.items():
            if len(value) == 40:
                lines.append(f"040000 tree {value}\t{name}")
            else:
                lines.append(f"100644 blob {self.git('hash-object', '-w', '--stdin', stdin=value)}\t{name}")
        return self.git("mktree", stdin="".join(line + "\n" for line in lines))

    def commit(self, tree, *parents):
        return self.git("commit-tree", tree, *[a for p in parents for a in ("-p", p)], "-m", "c")

    def failed(self, pin=None, **snapshot):
        record = {"orbit": {"commit": pin or self.pin}, "conn": {"tree": self.conn},
                  "snapshot": {"commit": self.snapshot, "parent": self.base, **snapshot}}
        return [name for name, ok in check.verify_import(self.repo, record).items() if not ok]

    def test_the_snapshot_passes_with_no_conn_commit_or_tag(self):
        self.assertEqual(self.git("for-each-ref", "--format=%(refname)"), "refs/heads/main")
        self.assertEqual(self.failed(), [])

    def test_a_different_conn_tree_fails(self):
        other = self.commit(self.tree(a="2", conn=self.tree(x="edited")), self.base)
        self.assertEqual(self.failed(commit=other), ["the snapshot is in HEAD's history", "conn/ in the snapshot is Conn's pinned tree",
                                                     "the rest of the snapshot is the base's tree"])

    def test_a_change_outside_conn_fails(self):
        other = self.commit(self.tree(a="changed", conn=self.conn), self.base)
        self.git("update-ref", "HEAD", other)
        self.assertEqual(self.failed(commit=other), ["the rest of the snapshot is the base's tree"])

    def test_a_second_parent_fails(self):
        conn_root = self.commit(self.conn)
        other = self.commit(self.tree(a="2", conn=self.conn), self.base, conn_root)
        self.git("update-ref", "HEAD", other)
        self.assertEqual(self.failed(commit=other), ["the snapshot's only parent is the Orbit base",
                                                     "HEAD's history has only the Orbit base's roots"])

    def test_another_parent_than_the_base_fails(self):
        other = self.commit(self.tree(a="2", conn=self.conn), self.pin)
        self.git("update-ref", "HEAD", other)
        self.assertEqual(self.failed(commit=other), ["the snapshot's only parent is the Orbit base"])

    def test_a_snapshot_outside_heads_history_fails(self):
        self.git("update-ref", "HEAD", self.base)
        self.assertEqual(self.failed(), ["the snapshot is in HEAD's history"])

    def test_an_orbit_pin_outside_the_base_fails(self):
        elsewhere = self.commit(self.tree(a="elsewhere"))
        self.assertEqual(self.failed(pin=elsewhere), ["the Orbit source pin is in the base's history"])

    def test_merging_old_conn_history_fails(self):
        old_conn = self.commit(self.tree(x="old"), self.commit(self.tree(x="older")))
        self.git("update-ref", "HEAD", self.commit(self.git("rev-parse", f"{self.head}^{{tree}}"), self.head, old_conn))
        self.assertEqual(self.failed(), ["HEAD's history has only the Orbit base's roots"])

    def test_a_shallow_history_fails(self):
        shallow = self.repo / "shallow"
        subprocess.run(["git", "clone", "-q", "--depth=2", f"file://{self.repo}", str(shallow)], env=self.env,
                       check=True, capture_output=True)
        self.repo = shallow
        failed = self.failed()
        self.assertIn("the history is complete (not shallow)", failed)
        self.assertIn("HEAD's history has only the Orbit base's roots", failed)


if __name__ == "__main__":
    unittest.main()
