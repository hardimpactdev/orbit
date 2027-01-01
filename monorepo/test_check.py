"""check.py's local steps and the shared selector on the real repository. Needs `cargo metadata`
in every Cargo workspace (no build), so it runs where the toolchains are installed: CI's tooling
job and agents' machines. tools/ci-plan's own tests use fake graphs."""

import contextlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from functools import cache
from pathlib import Path, PurePosixPath
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check  # noqa: E402
from check import ROOT, surfaces  # noqa: E402
import gate_names  # noqa: E402  (tools/ci-plan, on sys.path through check)

# Many tests plan a change to orbit-hub, whose whole source each plan reads.
check.rust_code = cache(check.rust_code)

# A direct unittest invocation resolves the real graphs before check.main() ever runs.
check.ensure_metadata_cargo()
GRAPHS = check._root_graphs()
WORKSPACE = check._root_workspace()
SHARED_OPERATIONS = "contracts/hub-shared-operations"
HUB_OPERATIONS = "contracts/hub-operations"
EXPORTER = "contracts/hub-openapi"
TYPESCRIPT = "contracts/typescript"


def select(*paths):
    return surfaces.select(set(paths), ROOT, GRAPHS)


def core_test_readers(path: str) -> set[str]:
    """The conn-core workspace packages whose tests read `path` via a fixed path (test-only)."""
    readers = surfaces.included_by(ROOT).get(path, set())
    tests_only = surfaces.test_readers(ROOT).get(path, set())
    names: set[str] = set()
    for source in readers:
        if not surfaces.under(source, "conn"):
            continue
        package = GRAPHS.package_of("conn-core", source)
        name = GRAPHS.members["conn-core"].get(package) if package else None
        if name and source in tests_only:
            names.add(name)
    return names


def load_module(rel):
    import importlib.util
    spec = importlib.util.spec_from_file_location(Path(rel).stem, ROOT / rel)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def heavy(result):
    """The check jobs beyond the light Hub inventory, which tooling runs for its own inputs alone
    (HubInventorySelection tests it): tooling counts only when its own checks are selected."""
    return result.jobs() - (set() if result.tooling_checks() else {"tooling"})


always_steps = check.always_steps


def setUpModule():
    # These tests are about what a change selects. AlwaysSteps covers what every change runs.
    patcher = patch.object(check, "always_steps", return_value=[])
    patcher.start()
    unittest.addModuleCleanup(patcher.stop)


def selected(*paths):
    steps, info = check.plan(list(paths), graphs=GRAPHS, workspace=WORKSPACE)
    return {(s.group, s.label) for s in steps}, info


@cache
def tracked():
    return set(subprocess.run(["git", "-C", str(ROOT), "ls-files", "-z"], check=True,
                              capture_output=True, text=True).stdout.split("\0")) - {""}


class AlwaysSteps(unittest.TestCase):
    """The naming audit runs on every change, as in CI's lint job, and is no evidence that a selected check ran."""

    LABELS = ["naming audit unit tests", "naming audit"]

    def main(self, *argv, audit=("true",), mac=False):
        steps = [check.Step(s.group, s.label, s.cwd, list(audit)) for s in always_steps()]
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(io.StringIO()) as out, \
                patch.object(check, "always_steps", return_value=steps), \
                patch.object(check, "IS_MAC", mac), patch.object(check, "IS_LINUX", not mac), \
                patch.object(check, "plan", side_effect=lambda paths, **_: ([check.Step("t", "own", ".", ["true"])], {})), \
                patch.object(check, "linux_task_check_steps", side_effect=lambda paths, steps, info: steps):
            report = Path(folder) / "report.json"
            with patch.object(sys, "argv", ["check.py", "run", "--report", str(report), *argv]):
                code = check.main()
            results = [(s["step"], s["result"]) for s in json.loads(report.read_text())["steps"] if s["step"] != "plan"]
        return code, out.getvalue(), results

    def test_the_steps_are_those_of_the_lint_job(self):
        import yaml
        lint = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]["lint"]
        runs = [step.get("run") for step in lint["steps"]]
        for step in always_steps():
            self.assertEqual((step.cwd, step.needs, step.deferred), (".", "", ""))
            self.assertTrue(check.static_step(step), step.label)
            self.assertIn(" ".join(["python3", *step.argv[1:]]), runs)

    def test_no_selection_runs_them_a_second_time(self):
        for path in ("contracts/check_naming_audit.py", "contracts/Cargo.lock"):
            self.assertFalse([label for _, label in selected(path)[0] if "naming" in label], path)

    def test_every_run_has_them_first_whatever_it_selects(self):
        for path in ("crates/hub/src/app.rs", "README.md", "conn/apps/ios/README.md"):
            for mode in ((), ("--strict",), ("--strict", "--task-check")):
                with self.subTest(path=path, mode=mode):
                    code, out, results = self.main(*mode, "--paths", path)
                    self.assertEqual(code, 0, out)
                    self.assertEqual(results, [*((label, "passed") for label in self.LABELS), ("own", "passed")])

    def test_a_refused_name_fails_the_run_before_a_slow_step(self):
        code, out, results = self.main("--strict", "--task-check", "--paths", "README.md", audit=("false",))
        self.assertEqual(code, 1, out)
        self.assertNotIn(("own", "passed"), results)

    def test_a_mac_runs_them_too(self):
        code, out, results = self.main("--strict", "--task-check", "--paths", "README.md", mac=True)
        self.assertEqual(code, 0, out)
        self.assertEqual(results, [*((label, "passed") for label in self.LABELS), ("own", "skipped")])
        self.assertIn("0 selected steps ran locally", out)

    def test_they_never_stand_in_for_a_selected_check(self):
        always = [check.Step(check.ALWAYS, "naming audit", ".", ["true"])]
        mac = check.Step("t", "mac", ".", ["true"], needs="macos", kind="platform")
        for steps, message in ((always, "the selection has no check step"), ([*always, mac], "no check step ran")):
            with self.subTest(message), contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(check.run_steps(steps, None, strict=True), 2)
            self.assertIn(message, out.getvalue())


class StrictRun(unittest.TestCase):
    """`run --strict`, the task check's mode: no silent pass."""

    def run_steps(self, steps, strict=True):
        # Other suites borrow this helper (StrictRun.run_steps(self, ...)), so it names its class.
        code, out, document = StrictRun.run_with_report(self, steps, strict)
        return code, out, [(r["step"], r["result"]) for r in document.get("steps", [])]

    def run_with_report(self, steps, strict=True, task_check=False):
        import contextlib
        import io
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            report = Path(directory) / "report.json"
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = check.run_steps(steps, str(report), strict, task_check)
            document = json.loads(report.read_text()) if report.exists() else {}
        return code, out.getvalue(), document

    def step(self, label, argv=("true",), needs="", kind="tool"):
        return check.Step("t", label, ".", list(argv), {}, needs, kind)

    def classes(self, document):
        return [(r["step"], r["result"], r["failure"]) for r in document["steps"]]

    def test_an_empty_selection_is_a_setup_failure(self):
        code, out, document = self.run_with_report([])
        self.assertEqual(code, 2)
        self.assertIn("the selection has no check step", out)
        self.assertEqual((document["status"], document["exit_code"]), ("setup_failure", 2))
        self.assertEqual(self.classes(document), [("selection", "failed", "setup")])

    def test_a_missing_tool_is_a_setup_failure_and_platform_and_live_steps_are_inapplicable(self):
        steps = [self.step("ran"), self.step("mac", needs="macos", kind="platform"),
                 self.step("nats", needs="nats-server (ORBIT_TEST_NATS_SERVER)", kind="live"),
                 self.step("lint", needs="actionlint")]
        code, out, results = self.run_steps(steps)
        self.assertEqual(code, 2)
        self.assertEqual(results, [("ran", "passed"), ("mac", "inapplicable"), ("nats", "inapplicable"),
                                   ("lint", "failed")])
        self.assertIn("INAPPLICABLE (platform)  [t] mac", out)
        self.assertIn("1 passed, 2 inapplicable (platform or live), 1 failed (0 check, 1 setup)", out)
        code, _, results = self.run_steps(steps[:3])
        self.assertEqual(code, 0)

    def test_a_program_missing_at_run_time_is_a_setup_failure(self):
        for argv in (("no-such-tool-for-check-py",), ("monorepo/no-such-script.sh",)):
            with self.subTest(argv=argv):
                code, out, document = self.run_with_report([self.step("x", argv)])
                self.assertEqual(code, 2, out)
                self.assertEqual(self.classes(document), [("x", "failed", "setup")])
                self.assertIn(f"missing {argv[0]}", out)
        # Interactively there is no tool check before the start: a program that cannot start is still setup.
        code, out, document = self.run_with_report([self.step("x", ("no-such-tool-for-check-py",))], strict=False)
        self.assertEqual(code, 2, out)
        self.assertEqual(self.classes(document), [("x", "failed", "setup")])
        self.assertIsNone(document["steps"][0]["exit_code"])
        self.assertIn("cannot start no-such-tool-for-check-py", out)

    def test_no_executed_step_is_a_setup_failure(self):
        code, out, document = self.run_with_report([self.step("mac", needs="macos", kind="platform")])
        self.assertEqual(code, 2)
        self.assertIn("no check step ran", out)
        self.assertEqual(self.classes(document), [("mac", "inapplicable", None), ("executed", "failed", "setup")])

    def test_a_failed_check_exits_1_with_its_own_exit_code(self):
        steps = [self.step("ok"), self.step("bad", ("sh", "-c", "exit 7", "synthetic-secret")),
                 self.step("mac", needs="macos", kind="platform")]
        code, out, document = self.run_with_report(steps)
        self.assertEqual(code, 1, out)
        self.assertEqual(self.classes(document), [("ok", "passed", None), ("bad", "failed", "check"),
                                                  ("mac", "inapplicable", None)])
        self.assertEqual([r.get("exit_code") for r in document["steps"]], [0, 7, None])
        self.assertEqual({k: document[k] for k in ("status", "exit_code", "failures")},
                         {"status": "check_failure", "exit_code": 1, "failures": {"check": 1, "setup": 0}})
        self.assertEqual(document["head"], check.git("rev-parse", "HEAD").strip())
        self.assertIn("FAIL  [t] bad in", out)
        self.assertIn("(exit 7)", out)
        summary = out.split("1 failed (1 check, 0 setup)")[-1]
        self.assertIn("[t] bad (exit 7)", summary)
        self.assertNotIn("synthetic-secret", summary)
        self.assertNotIn("synthetic-secret", json.dumps(document))

    def test_a_signal_is_reported_as_a_negative_exit_code(self):
        # SIGKILL comes from outside (the OOM killer, a stopped runner): setup. SIGSEGV is the code's own crash.
        for command, rc, code, failure in (("kill -9 $$", -9, 2, "setup"), ("kill -11 $$", -11, 1, "check")):
            with self.subTest(command=command):
                code_, out, document = self.run_with_report([self.step("killed", ("sh", "-c", command))])
                self.assertEqual(code_, code, out)
                self.assertEqual((document["steps"][0]["exit_code"], document["steps"][0]["failure"]), (rc, failure))

    def test_step_failure_class(self):
        cargo = ["dev/cargo.sh", "test", "--locked"]
        cases = [
            (cargo, 11, "setup"), (cargo, 2, "setup"), (["/srv/workspace/dev/cargo.sh", "clippy"], 11, "setup"),
            (cargo, 101, "check"), (cargo, 1, "check"),
            (["cargo", "test"], 11, "check"), (["sh", "-c", "exit 2"], 2, "check"), (["sh"], 1, "check"),
            (["xdev/cargo.sh"], 11, "check"), ([], 11, "check"), ([], 1, "check"),
        ]
        for argv, rc, expected in cases:
            with self.subTest(argv=argv, rc=rc):
                self.assertEqual(check.step_failure_class(argv, rc), expected)
        # Scripts named by their folder: the exporter's shape proofs and Conn Server's check.
        shape, server = ["hub-openapi/check-shape.sh"], ["tools/check.sh", "--group", "rust"]
        for argv, rc, cwd, expected in [
            (shape, 11, "contracts", "setup"), (shape, 2, "contracts", "setup"), (shape, 1, "contracts", "check"),
            (["contracts/hub-openapi/check-shape.sh"], 11, ".", "setup"), (shape, 11, ".", "check"),
            (server, 2, "conn/apps/server", "setup"), (server, 1, "conn/apps/server", "check"),
            (server, 11, "conn/apps/server", "check"), (server, 2, ".", "check"), (server, 2, "conn", "check"),
            (["../../../dev/cargo.sh", "test"], 11, "conn/apps/server", "setup"),
        ]:
            with self.subTest(argv=argv, rc=rc, cwd=cwd):
                self.assertEqual(check.step_failure_class(argv, rc, cwd), expected)
        cases = []
        for rc in (-1, -2, -9, -15, 129, 130, 137, 143, 124, 126, 127):
            cases += [(["sh"], rc, "setup"), (cargo, rc, "setup")]
        for rc in (-6, -11, -7, -4, -8, 134, 139, 135, 132, 136, 125, 128, 131, 255):
            cases += [(["sh"], rc, "check"), (cargo, rc, "check")]
        for argv, rc, expected in cases:
            with self.subTest(argv=argv, rc=rc):
                self.assertEqual(check.step_failure_class(argv, rc), expected)

    def run_exits(self, *exits, strict=True):
        """A report for steps whose programs exited as given, as (argv, rc) pairs, without running them."""
        steps = [self.step(f"s{i}", argv) for i, (argv, _) in enumerate(exits)]
        codes = iter((rc, []) for _, rc in exits)
        with patch.object(check, "run_program", side_effect=lambda *_: next(codes)):
            return self.run_with_report(steps, strict)

    def test_setup_exits_of_a_step_are_setup_failures(self):
        cargo = ("dev/cargo.sh", "test", "--locked")
        for argv, rc in [(cargo, 11), (cargo, 2), (("sh",), -9), (("sh",), -15), (("sh",), 137), (("sh",), 143),
                         (("sh",), 129), (("sh",), 130), (("sh",), 124), (("sh",), 126), (("sh",), 127)]:
            for strict in (True, False):
                with self.subTest(argv=argv, rc=rc, strict=strict):
                    code, out, document = self.run_exits((argv, rc), strict=strict)
                    self.assertEqual(code, 2, out)
                    self.assertEqual({k: document[k] for k in ("status", "exit_code", "failures")},
                                     {"status": "setup_failure", "exit_code": 2, "failures": {"check": 0, "setup": 1}})
                    self.assertEqual(self.classes(document), [("s0", "failed", "setup")])
                    self.assertEqual(document["steps"][0]["exit_code"], rc)
                    self.assertIn("FAIL (setup)  [t] s0 in", out)
                    self.assertIn(f"(exit {rc})", out)

    def test_code_exits_of_a_step_stay_check_failures(self):
        cargo = ("dev/cargo.sh", "test", "--locked")
        for argv, rc in [(cargo, 101), (cargo, 1), (("cargo", "test"), 11), (("sh",), 2), (("sh",), 11),
                         (("sh",), -6), (("sh",), -11), (("sh",), 134), (("sh",), 139), (cargo, 139)]:
            with self.subTest(argv=argv, rc=rc):
                code, out, document = self.run_exits((argv, rc))
                self.assertEqual(code, 1, out)
                self.assertEqual({k: document[k] for k in ("status", "exit_code", "failures")},
                                 {"status": "check_failure", "exit_code": 1, "failures": {"check": 1, "setup": 0}})
                self.assertEqual(self.classes(document), [("s0", "failed", "check")])
                self.assertIn("FAIL  [t] s0 in", out)
                self.assertNotIn("FAIL (setup)", out)

    def test_the_planned_shape_proof_and_server_check_keep_setup_exits(self):
        steps = [check.Step("contracts", "shape", "contracts", ["hub-openapi/check-shape.sh"]),
                 check.Step("conn-server", "rust", "conn/apps/server", ["tools/check.sh", "--group", "rust"])]
        for rcs, code, failures in [((11, 2), 2, {"check": 0, "setup": 2}), ((2, 1), 1, {"check": 1, "setup": 1}),
                                    ((1, 0), 1, {"check": 1, "setup": 0})]:
            with self.subTest(rcs=rcs):
                codes = iter((rc, []) for rc in rcs)
                with patch.object(check, "run_program", side_effect=lambda *_: next(codes)):
                    code_, out, document = self.run_with_report(steps)
                self.assertEqual((code_, document["exit_code"], document["failures"]), (code, code, failures), out)

    def test_a_check_failure_wins_over_a_refused_cargo_build(self):
        refused, failed = (("dev/cargo.sh", "clippy"), 11), (("dev/cargo.sh", "test"), 1)
        for order in ((refused, failed), (failed, refused)):
            with self.subTest(order=order):
                code, out, document = self.run_exits(*order)
                self.assertEqual(code, 1, out)
                self.assertEqual({k: document[k] for k in ("status", "exit_code", "failures")},
                                 {"status": "check_failure", "exit_code": 1, "failures": {"check": 1, "setup": 1}})
                self.assertIn("(1 check, 1 setup)", out)

    def test_a_check_failure_wins_over_a_setup_failure(self):
        steps = [self.step("lint", needs="actionlint"), self.step("bad", ("false",))]
        for order in (steps, steps[::-1]):
            with self.subTest(order=[s.label for s in order]):
                code, _, document = self.run_with_report(order)
                self.assertEqual(code, 1)
                self.assertEqual((document["status"], document["failures"]),
                                 ("check_failure", {"check": 1, "setup": 1}))

    def test_a_changed_lockfile_is_a_setup_failure(self):
        lock = "crates/proto/tests/fixtures/dependencies/Cargo.lock"
        original = (ROOT / lock).read_bytes()
        self.addCleanup((ROOT / lock).write_bytes, original)
        touch = self.step("edits a lockfile", ("sh", "-c", f"printf '# x\\n' >> {lock}"))
        code, out, document = self.run_with_report([touch])
        self.assertEqual(code, 2, out)
        self.assertEqual(self.classes(document), [("edits a lockfile", "passed", None), ("unchanged", "failed", "setup")])
        self.assertEqual(document["steps"][-1]["files"], [lock])
        (ROOT / lock).write_bytes(original)
        code, _, document = self.run_with_report([touch, self.step("bad", ("false",))])
        self.assertEqual(code, 1)

    def test_an_unwritable_report_is_a_setup_failure_unless_a_check_failed(self):
        import contextlib
        import io
        for steps, expected in (([self.step("ok")], 2), ([self.step("bad", ("false",))], 1)):
            with self.subTest(expected=expected), contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(check.run_steps(steps, "/nonexistent-folder/report.json", True), expected)
                self.assertIn("cannot write the report", out.getvalue())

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

    def cargo_failure(self, env, *argv):
        # Exercise main's PATH handling with real executables but reuse the repository include index.
        with patch.dict(os.environ, env, clear=True), patch.object(check, "_ROOT_WORKSPACE", None), \
                patch_argv(["check.py", *argv]), contextlib.redirect_stdout(io.StringIO()) as out, \
                contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(check.main(), 2, out.getvalue() + err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())
        return out.getvalue()

    def test_standalone_plan_finds_user_cargo_and_propagates_metadata_failure(self):
        with tempfile.TemporaryDirectory() as home:
            cargo = Path(home) / ".cargo/bin/cargo"
            cargo.parent.mkdir(parents=True)
            cargo.symlink_to(check.shutil.which("false"))
            for path in ("crates/agent/src/main.rs", "crates/hub/src/main.rs"):
                with self.subTest(path=path):
                    out = self.cargo_failure({"HOME": home, "PATH": home}, "plan", "--paths", path)
                    self.assertIn("cannot plan the checks: cargo metadata --locked", out)
                    self.assertIn("exited 1", out)

    def test_direct_unittest_import_finds_cargo_before_loading_graphs(self):
        with tempfile.TemporaryDirectory() as home:
            cargo = Path(home) / ".cargo/bin/cargo"
            cargo.parent.mkdir(parents=True)
            cargo.write_text('#!/bin/sh\necho "$@" > "$HOME/args"\nexit 42\n')
            cargo.chmod(0o755)
            # Stop at the first metadata command, without loading a second set of real graphs.
            run = subprocess.run(
                [sys.executable, "-B", "-c", "import monorepo.test_check"], cwd=ROOT,
                env={"HOME": home, "PATH": home}, capture_output=True, text=True)
            self.assertNotEqual(run.returncode, 0)
            self.assertEqual((Path(home) / "args").read_text().strip(), "metadata --locked --format-version 1")
            self.assertIn("returned non-zero exit status 42", run.stderr)

    def test_a_missing_cargo_fails_planning_clearly(self):
        with tempfile.TemporaryDirectory() as home:
            out = self.cargo_failure({"HOME": home, "PATH": home}, "run", "--strict", "--paths", "README.md")
        self.assertIn("cannot plan the checks: missing cargo", out)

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
        """On Linux, Orbit's cargo goes through dev/cargo.sh (build slots) and the Hub contract checker runs.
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
                (checker,) = [s for s in steps if s.argv == ["contracts/check-hub-api.sh"]]
                self.assertEqual((checker.needs == "", checker.kind), (linux, "platform"))
                drift = [s for s in steps if s.label == "operations against docs/openapi.json"]
                self.assertEqual([s.needs for s in drift], [""])
                (agent_mac,) = [s for s in steps if s.label == "macOS agent tests"]
                self.assertEqual(agent_mac.needs == "", mac)
                self.assertFalse(any("dev/cargo.sh" in s.argv for s in steps if not linux))

    def test_the_command_refuses_an_empty_or_unreadable_range(self):
        import tempfile
        for diff, message in (("HEAD..HEAD", "nothing to check"), ("refs/heads/no-such..HEAD", "cannot read")):
            with self.subTest(diff=diff), tempfile.TemporaryDirectory() as directory:
                report = Path(directory) / "report.json"
                run = subprocess.run([sys.executable, str(ROOT / "monorepo/check.py"), "run", "--strict", "--diff", diff,
                                      "--report", str(report)], capture_output=True, text=True)
                self.assertEqual(run.returncode, 2, run.stdout + run.stderr)
                self.assertIn(message, run.stdout)
                # The report exists even though nothing was planned.
                document = json.loads(report.read_text())
                self.assertEqual((document["status"], document["exit_code"]), ("setup_failure", 2))
                self.assertEqual(document["head"], check.git("rev-parse", "HEAD").strip())
                (step,) = document["steps"]
                self.assertEqual((step["step"], step["failure"]), ("range", "setup"))
                self.assertIn(message, step["message"])

    def test_a_planning_failure_writes_a_report(self):
        import contextlib
        import io
        import tempfile
        error = subprocess.CalledProcessError(101, ["cargo", "metadata", "--locked"])
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stdout(io.StringIO()) as out, \
                patch.object(check, "plan", side_effect=error), \
                patch.object(sys, "argv", ["check.py", "run", "--strict", "--paths", "README.md",
                                           "--report", f"{directory}/r.json"]):
            self.assertEqual(check.main(), 2)
            document = json.loads(Path(f"{directory}/r.json").read_text())
        self.assertIn("cargo metadata --locked exited 101", out.getvalue())
        self.assertEqual(self.classes(document), [("plan", "failed", "setup")])

    def test_an_unexpected_error_is_a_setup_failure_with_a_report(self):
        import contextlib
        import io
        import tempfile
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()) as err, \
                patch.object(check, "plan", side_effect=KeyError("surprise")), \
                patch.object(sys, "argv", ["check.py", "run", "--strict", "--paths", "README.md",
                                           "--report", f"{directory}/r.json"]):
            self.assertEqual(check.main(), 2)
            document = json.loads(Path(f"{directory}/r.json").read_text())
        self.assertIn("Traceback", err.getvalue())
        self.assertEqual(self.classes(document), [("internal", "failed", "setup")])

    def test_a_crash_outside_main_exits_2(self):
        # The module-level hook: an error before main() (here, at import) is never Python's default 1.
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / "check.py"
            script.write_text((ROOT / "monorepo/check.py").read_text().replace(
                "ROOT = Path(__file__).resolve().parent.parent", "ROOT = Path(__file__).resolve().parent.parent\nraise OSError('boom')", 1))
            run = subprocess.run([sys.executable, "-I", str(script), "run"], capture_output=True, text=True)
        self.assertEqual(run.returncode, 2, run.stdout + run.stderr)
        self.assertIn("OSError: boom", run.stderr)

    def test_usage_errors_exit_2(self):
        run = subprocess.run([sys.executable, "-I", str(ROOT / "monorepo/check.py"), "run", "--no-such-flag"],
                             capture_output=True, text=True)
        self.assertEqual(run.returncode, 2, run.stdout + run.stderr)


class ProseOnlyChanges(unittest.TestCase):
    """The exempt prose selects no CI job; a change of only that prose runs its own offline link
    check, so `run --strict` (the task check) passes it, and nothing else gains a step from it."""

    # Exempt prose by pattern that no tree has: the check's deleted-file branch, whatever the real
    # docs are. The tracked prose, if any, is checked too, so a real delete or rename is fine.
    FIXTURES = ["conn/apps/ios/ZZ-TEST-FIXTURE-ABSENT.md", "conn/apps/ios/docs/zz-test-fixture-absent.md",
                ".agents/skills/zz-test-fixture-absent/SKILL.md",
                ".agents/skills/zz-test-fixture-absent/references/zz.md"]

    def setUp(self):
        for path in self.FIXTURES:
            self.assertTrue(surfaces.is_prose(path) and not (ROOT / path).exists(), path)
        self.tracked_prose = sorted(p for p in tracked() if surfaces.is_prose(p))

    def assert_prose(self, paths):
        steps, _ = check.plan(paths, graphs=GRAPHS, workspace=WORKSPACE)
        step, = steps
        self.assertEqual(step.group, "prose")
        self.assertEqual(step.argv, [sys.executable, "-I", str(ROOT / "monorepo/check.py"), "prose", *sorted(paths)])
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(check.cmd_prose(paths), 0, out.getvalue())
        self.assertIn(f"{len(paths)} prose path(s), 0 problem(s)", out.getvalue())

    def test_strict_runs_pass_for_each_prose_file_and_together(self):
        paths = self.FIXTURES + self.tracked_prose
        for path in paths:
            with self.subTest(path=path):
                self.assert_prose([path])
        # Parse the strict run here using the shared graphs. Its one real subprocess runs the prose CLI.
        with patch_argv(["check.py", "run", "--strict", "--paths", *paths]), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(check.main(), 0, out.getvalue())
        self.assertIn("PASS  [prose] links in the changed prose", out.getvalue())
        self.assertIn("1 passed, 0 inapplicable (platform or live), 0 failed", out.getvalue())

    def test_agent_instructions_are_checked_alone_together_and_beside_prose(self):
        instructions = list(surfaces.AGENT_INSTRUCTIONS)
        # Every tracked AGENTS.md is listed, so an edit of any one passes a strict run.
        self.assertEqual(sorted(p for p in tracked() if Path(p).name == "AGENTS.md"), sorted(instructions))
        for paths in (*([p] for p in instructions), instructions, [self.FIXTURES[0], *instructions]):
            with self.subTest(paths=paths):
                self.assert_prose(paths)
                self.assertEqual(check.plan(paths, graphs=GRAPHS, workspace=WORKSPACE)[1]["jobs"], [])
        with patch_argv(["check.py", "run", "--strict", "--paths", "AGENTS.md"]), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(check.main(), 0, out.getvalue())
        self.assertIn("PASS  [prose] links in the changed prose", out.getvalue())
        # A guide beside code leaves the code's selection as it is: no job or step more, none less.
        for code in (["crates/ext-tasks/src/lib.rs"], ["conn/apps/server/crates/conn-mcp/src/lib.rs"]):
            with self.subTest(code=code):
                steps, info = check.plan(code, graphs=GRAPHS, workspace=WORKSPACE)
                mixed, mixed_info = check.plan([*code, *instructions], graphs=GRAPHS, workspace=WORKSPACE)
                self.assertTrue(steps)
                self.assertEqual([(s.group, s.label, s.argv) for s in mixed], [(s.group, s.label, s.argv) for s in steps])
                self.assertEqual(mixed_info["jobs"], info["jobs"])

    def test_agent_instruction_size_limit(self):
        limit = check.AGENT_INSTRUCTION_BYTES
        self.assertEqual(limit, 8192)
        self.assertEqual(check.oversized_instructions(sorted(tracked())), [])
        code, nested = "crates/x/src/lib.rs", "crates/x/AGENTS.md"
        with tempfile.TemporaryDirectory() as folder, tempfile.TemporaryDirectory() as outside:
            root = Path(folder)
            subprocess.run(["git", "init", "-q", folder], check=True)
            for path in ("conn/AGENTS.md", nested, code):
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text("x\n")

            def run(*argv):
                """check.main() with a stub step for a selection: (exit code, output, report, steps it ran)."""
                ran = []

                def run_steps(steps, report, *_):
                    ran.extend(steps)
                    return check.write_report(report, [])
                report = root / "report.json"
                report.unlink(missing_ok=True)
                with patch.object(check, "plan", return_value=(["step"], {})), \
                        patch.object(check, "run_steps", run_steps), \
                        patch_argv(["check.py", *argv, *(["--report", str(report)] if argv[0] == "run" else [])]), \
                        contextlib.redirect_stdout(io.StringIO()) as out:
                    code = check.main()
                return code, out.getvalue(), json.loads(report.read_text()) if report.exists() else None, ran

            with patch.object(check, "ROOT", root):
                for content in (b"x", "\u00e9".encode()):  # 8 KiB of two-byte characters is half as many characters
                    at_limit = content * (limit // len(content))
                    for path, selector in (("conn/AGENTS.md", ["prose", "conn/AGENTS.md"]),
                                           ("conn/AGENTS.md", ["run", "--strict", "--paths", "conn/AGENTS.md", code]),
                                           (nested, ["run", "--strict", "--paths", nested]),
                                           (nested, ["run", "--strict", "--paths", nested, code])):
                        with self.subTest(content=content, selector=selector):
                            (root / path).write_bytes(at_limit)
                            result, out, _, ran = run(*selector)
                            self.assertEqual(result, 0, out)
                            self.assertEqual(ran, ["step"] if selector[0] == "run" else [])
                            (root / path).write_bytes(at_limit + b"x")
                            result, out, report, ran = run(*selector)
                            self.assertEqual((result, ran), (1, []), out)
                            self.assertIn(f"{path}: {limit + 1} bytes, over the {limit}-byte limit", out)
                            if report:
                                self.assertEqual((report["status"], report["failures"]),
                                                 ("check_failure", {"check": 1, "setup": 0}))
                                self.assertIn(path, report["steps"][0]["message"])
                            (root / path).write_text("x\n")

                # One guide is one problem: its CLAUDE.md link adds none, and a link out of the tree is not read.
                (root / "conn/AGENTS.md").write_bytes(b"x" * (limit + 1))
                (root / "conn/CLAUDE.md").symlink_to("AGENTS.md")
                (Path(outside) / "big.md").write_bytes(b"x" * (limit + 1))
                (root / nested).unlink()
                (root / nested).symlink_to(Path(outside) / "big.md")
                (root / "README.md").write_bytes(b"x" * (limit + 1))
                self.assertEqual(len(check.oversized_instructions(
                    ["conn/AGENTS.md", "conn/CLAUDE.md", nested, "README.md", "gone/AGENTS.md"])), 1)
                # Ordinary long prose, an alias alone and a deleted guide reach their selection unhindered.
                for paths in (["README.md"], ["conn/CLAUDE.md"], ["gone/AGENTS.md"], ["gone/AGENTS.md", code]):
                    with self.subTest(paths=paths):
                        self.assertEqual(run("run", "--strict", "--paths", *paths)[::3], (0, ["step"]))
                # A plan reports the selection and judges nothing.
                with patch.object(check, "print_plan"):
                    self.assertEqual(run("plan", "--paths", "conn/AGENTS.md", code)[0], 0)

    def test_other_changes_gain_no_prose_step(self):
        for paths in (["CLAUDE.md"], ["AGENTS.md", "CLAUDE.md"], ["AGENTS.md", "newtop/x"], ["conn/README.md"],
                      ["conn/apps/server/CLAUDE.md"],
                      ["monorepo/README.md", "CLAUDE.md"], ["monorepo/README.md", "conn/CLAUDE.md"],
                      ["monorepo/README.md", "AGENTS.md", "newtop/x"],
                      ["monorepo/README.md", "AGENTS.md", "apps/macos/Sources/x.swift"],
                      ["conn/apps/ios/docs/features.md", "conn/apps/ios/Conn/features.md", "AGENTS.md"],
                      ["conn/apps/ios/README.md", "conn/apps/server/README.md"],
                      ["conn/apps/ios/README.md", "apps/macos/Sources/x.swift"],
                      ["conn/apps/ios/README.md", "conn/apps/ios/project.yml"],
                      ["conn/apps/ios/docs/sub/x.md"], ["conn/apps/ios/Conn/README.md"],
                      [".agents/skills/x/scripts/x.py"], [".agents/skills/x/agents/openai.yaml"],
                      [".agents/skills/x/SKILL.md", ".agents/skills/x/scripts/x.py"]):
            with self.subTest(paths=paths):
                steps, _ = check.plan(paths)
                self.assertNotIn("prose", {s.group for s in steps})
        for paths in (["CLAUDE.md"], ["conn/CLAUDE.md"], ["AGENTS.md", "CLAUDE.md"], ["README.md"],
                      ["monorepo/README.md", "CLAUDE.md"],
                      [".agents/skills/x/scripts/x.py"], [".agents/skills/x/agents/openai.yaml"],
                      [".agents/skills/x/SKILL.md", ".agents/skills/x/scripts/x.py"]):
            with self.subTest(paths=paths):
                code, out, _ = StrictRun.run_steps(self, check.plan(paths)[0])
                self.assertEqual(code, 2, out)
                self.assertIn("FAIL  the selection has no check step", out)
        if not check.IS_MAC:
            for extra in ([], ["AGENTS.md"]):
                paths = ["conn/apps/ios/README.md", "apps/macos/Tests/OrbitCoreTests/x.swift", *extra]
                code, out, _ = StrictRun.run_steps(self, check.plan(paths)[0])
                self.assertEqual(code, 2, out)
                self.assertIn("no check step ran", out)

    def test_trusted_and_ios_inputs_keep_their_checks(self):
        steps, info = check.plan(["monorepo/README.md", "monorepo/check.py"])
        self.assertTrue(info["full"])
        self.assertNotIn("prose", {s.group for s in steps})
        steps, _ = check.plan(["conn/apps/ios/README.md", "conn/apps/ios/project.yml"])
        self.assertEqual({s.group for s in steps}, {"conn-ios"})

    def test_the_prose_command_refuses_other_paths(self):
        for paths in ([], ["README.md"], ["conn/apps/ios/docs/sub/x.md"], ["monorepo/README.md", "monorepo/check.py"],
                      ["CLAUDE.md"], ["AGENTS.md", "conn/CLAUDE.md"], ["AGENTS.md", "newtop/x"],
                      ["docs/AGENTS.md"], ["monorepo/README.md", "CLAUDE.md"]):
            with self.subTest(paths=paths):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    self.assertEqual(check.cmd_prose(paths), 2)
                self.assertIn("not exempt prose", out.getvalue())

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

    def test_agent_instructions_fail_on_broken_links_conflicts_and_links_to_a_deleted_one(self):
        import tempfile
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "conn").mkdir()
            (root / "AGENTS.md").write_text("[conn](conn/AGENTS.md)\n")
            (root / "conn/AGENTS.md").write_text("[up](../AGENTS.md)\n")
            subprocess.run(["git", "-C", str(root), "add", "-A"], check=True)

            def prose(path):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    return check.cmd_prose([path]), out.getvalue()

            with patch.object(check, "ROOT", root):
                self.assertEqual(prose("AGENTS.md")[0], 0)
                (root / "conn/AGENTS.md").write_text("[gone](missing.md)\n<<<<<<< ours\n")
                code, out = prose("conn/AGENTS.md")
                self.assertEqual(code, 1)
                self.assertIn("conn/AGENTS.md: broken link missing.md", out)
                self.assertIn("conn/AGENTS.md: conflict marker", out)
                (root / "conn/AGENTS.md").unlink()
                code, out = prose("conn/AGENTS.md")
                self.assertEqual(code, 1)
                self.assertIn("AGENTS.md: links to deleted conn/AGENTS.md", out)

    def test_prose_never_reads_through_a_symlink(self):
        with tempfile.TemporaryDirectory() as folder, tempfile.TemporaryDirectory() as outside:
            root, external = Path(folder), Path(outside) / "AGENTS.md"
            subprocess.run(["git", "init", "-q", folder], check=True)
            external.write_text("<<<<<<< synthetic-external\n[gone](synthetic-missing.md) [app](apps/server/AGENTS.md)\n"
                                + "x" * check.AGENT_INSTRUCTION_BYTES)
            (root / "conn/apps").mkdir(parents=True)
            (root / "AGENTS.md").write_text("[conn](conn/AGENTS.md)\n")
            (root / "conn/AGENTS.md").symlink_to(external)
            (root / "conn/apps/gpui").symlink_to(outside)  # a guide below a linked folder
            subprocess.run(["git", "-C", folder, "add", "-A"], check=True)

            def prose(*paths):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    code = check.cmd_prose(list(paths))
                self.assertNotIn("synthetic", out.getvalue())
                return code, out.getvalue()

            with patch.object(check, "ROOT", root):
                for path in ("conn/AGENTS.md", "conn/apps/gpui/AGENTS.md"):
                    with self.subTest(path=path):
                        code, out = prose(path)
                        self.assertEqual(code, 0, out)
                        self.assertIn(f"SKIP {path}: reached through a symlink, not read", out)
                # The deleted-guide scan: the external file links to the deleted guide, and is not read either.
                code, out = prose("conn/apps/server/AGENTS.md")
                self.assertEqual(code, 0, out)
                # The checkout's own Markdown still counts, once: its CLAUDE.md alias repeats nothing.
                (root / "AGENTS.md").write_text("[app](conn/apps/server/AGENTS.md)\n")
                (root / "CLAUDE.md").symlink_to("AGENTS.md")
                subprocess.run(["git", "-C", folder, "add", "-A"], check=True)
                code, out = prose("conn/apps/server/AGENTS.md")
                self.assertEqual(code, 1)
                self.assertEqual(out.count("links to deleted conn/apps/server/AGENTS.md"), 1)

    def test_a_skill_is_checked_when_edited_and_when_deleted(self):
        import tempfile
        from unittest.mock import patch
        skill = ".agents/skills/demo/SKILL.md"
        reference = ".agents/skills/demo/references/more.md"
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / reference).parent.mkdir(parents=True)
            (root / skill).write_text("[more](references/more.md) [guide](../../../README.md)\n")
            (root / reference).write_text("[up](../SKILL.md#steps)\n")
            readme = root / "README.md"
            readme.write_text("Run the `demo` skill.\n")
            subprocess.run(["git", "-C", str(root), "add", "-A"], check=True)

            def prose(*paths):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    return check.cmd_prose(list(paths)), out.getvalue()

            with patch.object(check, "ROOT", root):
                self.assertEqual(prose(skill, reference)[0], 0)
                (root / skill).write_text("[more](references/none.md)\n")
                code, out = prose(skill)
                self.assertEqual(code, 1)
                self.assertIn(f"{skill}: broken link references/none.md", out)
                # The whole skill is deleted and nothing links to it: a mention in code is no link.
                (root / skill).unlink()
                (root / reference).unlink()
                self.assertEqual(prose(skill, reference)[0], 0)
                # A tracked Markdown file still links to it.
                readme.write_text(f"[demo]({skill})\n")
                code, out = prose(skill, reference)
                self.assertEqual(code, 1)
                self.assertIn(f"README.md: links to deleted {skill}", out)


class StubInventory:
    """Stands in for contracts/hub_inventory.py in api-drift's synthetic roots."""

    class InputError(Exception):
        pass

    def __init__(self, lines=(), problems=(), error=None):
        self.lines, self.problems, self.error = list(lines), list(problems), error

    def build(self, root, document, catalogue, require_callers):
        if self.error:
            raise self.InputError(self.error)
        return {}, self.problems

    def summary_lines(self, inventory):
        return self.lines


class ApiDrift(unittest.TestCase):
    """api-drift reads operations.txt's three kinds: generated, `contract` (defined in
    contracts/hub-shared-operations) and `unsupported`."""

    def drift(self, listed, served, defined=("operation-show",), inventory=None):
        import contextlib
        import io
        import tempfile
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            api = root / "conn/apps/server/crates/conn-hub-api"
            api.mkdir(parents=True)
            (root / "docs").mkdir()
            doc = json.dumps({"paths": {f"/{o}": {"get": {"operationId": o}} for o in served}}).encode()
            (root / "docs/openapi.json").write_bytes(doc)
            (api / "operations.txt").write_text(listed)
            src = root / "contracts/hub-shared-operations/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("pub struct Operation { pub operation_id: &'static str }\n")
            (src / "ops.rs").write_text("".join(f'const X: Operation = Operation {{ operation_id: "{o}" }};\n'
                                                for o in defined))
            out = io.StringIO()
            with patch.object(check, "ROOT", root), contextlib.redirect_stdout(out), \
                    patch.object(check, "load_inventory_module", lambda: inventory or StubInventory()):
                code = check.cmd_api_drift()
        return code, out.getvalue()

    def test_the_inventory_prints_its_counts_and_fails_on_its_problems(self):
        listed = "a\n"
        code, out = self.drift(listed, ["a"], inventory=StubInventory(lines=["inventory: 1 documented"]))
        self.assertEqual(code, 0, out)
        self.assertIn("inventory: 1 documented", out)
        code, out = self.drift(listed, ["a"], inventory=StubInventory(problems=["documented but not registered: GET /a (a)"]))
        self.assertEqual(code, 1, out)
        self.assertIn("FAIL inventory: documented but not registered: GET /a (a)", out)
        code, out = self.drift(listed, ["a"], inventory=StubInventory(error="cannot read x"))
        self.assertEqual(code, 2, out)
        self.assertIn("ERROR inventory: cannot read x", out)

    def test_contract_ids_are_counted_apart_and_must_be_served_and_defined(self):
        listed = ("a\ncontract operation-show # GET /operation-show\n"
                  "unsupported gone # GAP: still called\nunsupported old # no caller\n")
        code, out = self.drift(listed, ["a", "operation-show"])
        self.assertEqual(code, 0, out)
        self.assertIn("generated: 1; contract (contracts/hub-shared-operations): 1; unsupported: 2", out)
        self.assertIn("listed: 4", out)
        self.assertIn("CONTRACT operation-show: GET /operation-show", out)
        self.assertNotIn("FAIL", out)

    def test_refusals(self):
        cases = {
            "contract but not served: operation-show": ("contract operation-show\n", ["x"], ("operation-show",)),
            "contract but not defined in contracts/hub-shared-operations: other": ("contract other\n", ["other"], ()),
            "unsupported but served: old": ("unsupported old # r\n", ["old"], ()),
            "generated but not served: a": ("a\n", [], ()),
            "operations.txt lists a twice": ("a\ncontract a\n", ["a"], ("a",)),
            "cannot read": ("contract\n", [], ()),
        }
        for problem, (listed, served, defined) in cases.items():
            with self.subTest(problem):
                code, out = self.drift(listed, served, defined)
                self.assertEqual(code, 1, out)
                self.assertIn(problem, out)

    def test_no_whole_document_pin_is_read(self):
        # Nothing pins docs/openapi.json's sha256: with no openapi.source or tests/openapi.sha256,
        # operations Conn does not list come and go without a failure.
        for served in (["a"], ["a", "unrelated"], ["a", "other", "unrelated"]):
            with self.subTest(served=served):
                code, out = self.drift("a\n", served)
                self.assertEqual(code, 0, out)
                self.assertNotIn("FAIL", out)
                self.assertNotIn("pin", out)

    def test_the_real_list_keeps_the_historical_46(self):
        import io
        import contextlib
        out = io.StringIO()
        inventory, result, _, _ = HubInventorySelection.real_inventory()
        with contextlib.redirect_stdout(out), patch.object(check, "load_inventory_module", return_value=inventory), \
                patch.object(inventory, "build", return_value=result) as build:
            self.assertEqual(check.cmd_api_drift(), 0, out.getvalue())
        build.assert_called_once_with(ROOT, ROOT / "docs/openapi.json", None, False)
        # Generated consumers can join operations.txt after the frozen release 2214 list.
        problems = []
        listed = inventory.conn_lists(ROOT, problems)
        self.assertEqual(problems, [])
        generated = {op for op, decision in listed.items() if decision["kind"] == "generated"}
        self.assertIn("remote-control-token", generated)
        self.assertIn(f"generated: {len(generated)}; contract (contracts/hub-shared-operations): 4; "
                      f"unsupported: 30, of them still called by Conn (GAP): 0; listed: {len(listed)}",
                      out.getvalue().splitlines())
        # Every `contract` id in conn-hub-api's operations.txt is defined in contracts/hub-shared-operations.
        # Hub also defines operations that Conn does not list or generates from OpenAPI
        # (remote-control-token), so only the contract ids must be a subset.
        self.assertLessEqual({"conn-environment-session", "operation-show", "instance-wake", "conn-me"},
                             check.shared_operation_ids())
        self.assertIn("CONTRACT instance-wake: POST /api/v1/instances/{instance}/wake", out.getvalue())
        self.assertIn("CONTRACT conn-me: GET /api/v1/conn/me", out.getvalue())
        self.assertNotIn("contract but not", out.getvalue())
        openapi = json.loads((check.ROOT / "docs" / "openapi.json").read_text())
        expected_paths = len(openapi["paths"])
        expected_ops = sum(
            1 for methods in openapi["paths"].values()
            for method, spec in methods.items()
            if method in {"get", "post", "put", "patch", "delete", "head", "options"} and isinstance(spec, dict) and spec.get("operationId")
        )
        self.assertIn(f"inventory: {expected_ops} documented operations over {expected_paths} paths", out.getvalue())
        self.assertIn("historical (release 2214, not coverage): 46 ids, 30 unsupported, 0 GAP", out.getvalue())
        # The GAP ids by name: the Conn Server calls the Hub still does not serve. None is left.
        gaps = sorted(line.split()[1].rstrip(":") for line in out.getvalue().splitlines() if line.startswith("   GAP "))
        self.assertEqual(gaps, [])
        # Retired with the Conn Server's peer-link pairing (2B-7), managed mode (2D-3) and the thread title upload
        # (2D-7): no caller is left, so none is a GAP any more.
        for retired in ("conn-pairing-create", "conn-pairing-show", "conn-managed-ack", "conn-managed-authority",
                        "conn-managed-introspect", "conn-managed-realtime", "conn-thread-record"):
            self.assertNotIn(f"   GAP {retired}:", out.getvalue())


class TypeScriptLane(unittest.TestCase):
    def test_steps_use_the_pinned_bun_and_node_24(self):
        os.environ["CONN_BUN"] = "/opt/bun-pinned/bin/bun"
        try:
            steps = check.typescript_steps()
        finally:
            del os.environ["CONN_BUN"]
        self.assertEqual([s.label.split(" (")[0] for s in steps],
                         [f"bun {check.typescript_bun_pin()}", "node 24", "install", "check.sh"])
        self.assertTrue(all(s.cwd == "contracts/typescript" for s in steps))
        self.assertTrue(all(s.env["PATH"].startswith("/opt/bun-pinned/bin" + os.pathsep) for s in steps))
        self.assertEqual(steps[2].argv, ["/opt/bun-pinned/bin/bun", "install", "--frozen-lockfile"])
        self.assertEqual(steps[3].argv, ["sh", "check.sh"])
        # The version gate names the package pin and the lane's; both must be one Bun.
        self.assertEqual(steps[0].argv[-2:], [check.typescript_bun_pin(), check.pinned_bun(check.LANE_BUN)])

    def test_differing_bun_pins_fail(self):
        import contextlib
        import io
        out = io.StringIO()
        with patch_argv(["check.py", "bun-version", "1.4.3", "1.4.0"]), contextlib.redirect_stdout(out):
            self.assertEqual(check.main(), 1)
        self.assertIn("bun pins differ", out.getvalue())


def patch_argv(argv):
    from unittest.mock import patch
    return patch.object(sys, "argv", argv)


class SelectorOnRealGraphs(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # plan_paths and releases_only also load metadata. Share only this checkout's immutable
        # graphs, leaving the archived comparison base to resolve its own dependencies.
        for module, name, shared in ((check.ci_plan, "metadata", WORKSPACE), (surfaces, "load_graphs", GRAPHS)):
            load = getattr(module, name)
            patcher = patch.object(module, name, lambda root, load=load, shared=shared:
                                   shared if root == ROOT else load(root))
            patcher.start()
            cls.addClassCleanup(patcher.stop)

    def test_remote_control_inputs_match_locked_path_dependencies(self):
        metadata = surfaces.cargo_metadata(ROOT, "apps/remote-control")
        inputs = {
            Path(pkg["manifest_path"]).parent.relative_to(ROOT).as_posix() + "/"
            for pkg in metadata["packages"]
            if pkg["source"] is None and pkg["id"] != metadata["resolve"]["root"]
        }
        self.assertEqual(inputs, set(surfaces.REMOTE_CONTROL_INPUTS))
        self.assertIn("apps/remote-control/Cargo.lock", check.LOCKFILES)

    def test_screen_transport_reaches_the_viewer_and_remote_control(self):
        for path in ("contracts/screen-transport/Cargo.toml", "contracts/screen-transport/src/lib.rs"):
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.contracts)
                self.assertIn("conn-client", result.core)
                self.assertEqual(heavy(result), {"remote-control", "conn-checks", "conn-gpui", "conn-ios"})
                self.assertFalse(result.server or result.hub_api)
        self.assertEqual(heavy(select("contracts/screen-transport/PROVENANCE.md")), set())

    def test_the_products_share_no_path_dependency(self):
        # Conn reaches outside conn/ only into the neutral contracts/ workspace.
        shared = set()
        for key in surfaces.CONN_WORKSPACES:
            for folder in GRAPHS.packages[key.key]:
                self.assertTrue(folder.startswith(("conn/", "contracts/")), folder)
                if folder.startswith("contracts/"):
                    shared.add(folder)
        self.assertEqual(shared, {SHARED_OPERATIONS, "contracts/bus-client", "contracts/bus-proto",
                                  "contracts/github-pr", "contracts/screen-transport"})
        # Orbit reaches contracts/ only for the operations its Hub answers from (the shared ones
        # and the Hub's own), the message bus's wire format and client, and the shared pure PR helpers.
        # The crates sit below the root, so the root workspace resolves them as members: plan.py plans
        # and releases them like Orbit crates. The exporter (hub-openapi) is in no product's graph.
        orbit = WORKSPACE
        self.assertTrue(all(not path.startswith("conn") for path in orbit.paths.values()))
        self.assertEqual({p for p in orbit.paths.values() if p.startswith("contracts")},
                         {SHARED_OPERATIONS, HUB_OPERATIONS, "contracts/bus-client", "contracts/bus-proto",
                          "contracts/github-pr"})
        self.assertEqual(orbit.paths["orbit-hub-shared-operations"], SHARED_OPERATIONS)
        self.assertTrue({"orbit-hub", "orbit-hub-core", "orbit-extension"}
                        <= check.ci_plan.closure({"orbit-hub-shared-operations"}, orbit.normal))

    def test_the_hub_operations_crate_selects_the_hub_and_no_conn_client(self):
        """contracts/hub-operations is in no Conn workspace: its sources run the contracts workspace,
        the Hub API contract, the TypeScript check and the static inventory (it writes the
        document's derived slots), and Orbit's users through orbit-proto, never GPUI, conn-core,
        the Conn Server or iOS."""
        for key in surfaces.CONN_WORKSPACES:
            self.assertNotIn(HUB_OPERATIONS, GRAPHS.packages[key.key], key.key)
        sources = sorted(str(p.relative_to(ROOT)) for p in (ROOT / HUB_OPERATIONS / "src").rglob("*.rs"))
        self.assertIn(f"{HUB_OPERATIONS}/src/task.rs", sources)
        for path in sources:
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.contracts and result.hub_api and result.typescript
                                and result.hub_inventory)
                self.assertEqual(heavy(result), {"remote-control", "conn-checks"})
                self.assertFalse(result.gpui or result.core or result.server or result.ios or result.full)
        orbit, conn = check.selection(sources)
        self.assertTrue({"orbit-hub-operations", "orbit-proto", "orbit-ext-tasks", "orbit-hub", "orbit-agent"}
                        <= set(orbit.packages))
        self.assertNotIn("orbit-hub-shared-operations", orbit.packages)
        selected = json.loads(check.ci_plan.outputs(orbit, conn)["selected"])
        for job in ("conn-gpui", "conn-ios", "conn-server-checks", "conn-server-ci"):
            self.assertNotIn(job, selected)

    def test_the_shared_operations_crate_selects_hub_and_clients(self):
        """contracts/hub-shared-operations is a path package of Orbit's Hub and Agent (via
        orbit-proto) and of conn-hub-api (so conn-orbit, conn-ffi, Desktop and Server), and the
        source of the document's derived slots: its library sources and manifest run every user's
        checks, the contracts workspace, the Hub API contract and the TypeScript bridge's check.
        Its tests/ build in the contracts workspace alone (a path dependency compiles only the
        library), so they run the contracts workspace, the API contract (which runs them by name)
        and the TypeScript check, plus the own check of a Conn crate that reads one of their
        fixtures. Remote Control checks the entire crate folder. Only its library releases, and only the Hub and
        Agent. Its PROVENANCE.md is prose: no check, no release."""
        users = {"remote-control", "conn-checks", "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios"}
        self.assertTrue({"conn/apps/server/crates/conn-hub-api"} <= GRAPHS.normal[SHARED_OPERATIONS])
        files = sorted(str(p.relative_to(ROOT)) for p in (ROOT / SHARED_OPERATIONS).rglob("*") if p.is_file())
        self.assertIn(f"{SHARED_OPERATIONS}/Cargo.toml", files)
        provenance = f"{SHARED_OPERATIONS}/PROVENANCE.md"
        self.assertIn(provenance, files)
        tests = [p for p in files if p.startswith(f"{SHARED_OPERATIONS}/tests/")]
        self.assertTrue(any(p.endswith(".rs") for p in tests))
        # Fixtures under tests/ that conn-core tests read (include_str!) run only those crates' checks, not their users'.
        wake_fixture = f"{SHARED_OPERATIONS}/tests/instance-wake.json"
        self.assertIn("conn-orbit", core_test_readers(wake_fixture))
        for path in files:
            if path == provenance:
                continue
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.contracts and result.hub_api and result.typescript)
                self.assertFalse(result.full or result.unknown)
                if path in tests:
                    readers = core_test_readers(path)
                    self.assertEqual(result.core, readers)
                    self.assertEqual(heavy(result), {"remote-control", "conn-checks"} | ({"conn-gpui"} if readers else set()))
                    self.assertFalse(result.server or result.ios or result.server_release)
                    continue
                self.assertEqual(heavy(result), users)
                self.assertTrue(result.server and result.gpui and result.ios)
                self.assertTrue({"conn-orbit", "conn-ffi"} <= result.core)
        sources = [p for p in files if "/src/" in p]
        orbit, conn = check.selection(sources)
        self.assertTrue(
            {"orbit-hub-shared-operations", "orbit-hub", "orbit-hub-core", "orbit-proto", "orbit-agent"}
            <= set(orbit.packages)
        )
        self.assertEqual(orbit.releases, ["orbit-hub", "orbit-agent"])
        out = check.ci_plan.outputs(orbit, conn)
        self.assertEqual((out["hub_changed"], out["agent_changed"]), (True, True))
        orbit, conn = check.selection([p for p in files if "/tests/" in p])
        self.assertIn("orbit-hub-shared-operations", orbit.packages)
        self.assertTrue(conn.hub_api and conn.typescript)
        self.assertEqual(orbit.releases, [])
        orbit, conn = check.selection([provenance])
        self.assertEqual((orbit.packages, orbit.releases, heavy(conn)), ([], [], set()))
        self.assertEqual(check.ci_plan.orbit_jobs(orbit), set())

    def test_the_exporter_runs_its_consumers_checks_and_releases_nothing(self):
        """contracts/hub-openapi is only in the contracts workspace, but it writes the document's
        derived slots: its sources, tests, manifest and check-shape.sh run the contracts job (fmt,
        clippy, its tests, the shape proofs), the Hub API contract (export twice, served bytes,
        every pin, Orbit's fixture answers, Conn regenerated) and the TypeScript bridge's check.
        No product Cargo graph holds it, so no product build, Rust job or release follows; the
        selected checks and the releases are decided apart. Its PROVENANCE.md is prose."""
        for ws, packages in GRAPHS.packages.items():
            self.assertNotIn(EXPORTER, packages, ws)
        files = sorted(str(p.relative_to(ROOT)) for p in (ROOT / EXPORTER).rglob("*") if p.is_file())
        provenance = f"{EXPORTER}/PROVENANCE.md"
        self.assertTrue({f"{EXPORTER}/tests/assemble.rs", f"{EXPORTER}/check-shape.sh",
                         f"{EXPORTER}/Cargo.toml", provenance} <= set(files))
        sources = [p for p in files if p != provenance]
        for path in sources:
            with self.subTest(path):
                result = select(path)
                self.assertEqual(heavy(result), {"conn-checks"})
                self.assertTrue(result.contracts and result.hub_api and result.typescript)
                self.assertFalse(result.server or result.server_release or result.core or result.gpui
                                 or result.ios or result.full or result.unknown)
                orbit, conn = check.selection([path])
                # Checks: the contracts lane, the API lane, the panels lane's TypeScript step.
                out = check.ci_plan.outputs(orbit, conn)
                self.assertEqual(json.loads(out["selected"]), ["conn-checks", "lint"])
                self.assertEqual((out["conn_contracts"], out["conn_hub_api"], out["conn_typescript"]),
                                 (True, True, True))
                # Releases: none, whatever the publishing switch says.
                self.assertEqual((orbit.packages, orbit.releases, orbit.docs), ([], [], False))
                self.assertEqual((out["releases"], out["hub_changed"], out["agent_changed"]),
                                 ("[]", False, False))
                self.assertFalse(conn.server_release)
        orbit, conn = check.selection([provenance])
        self.assertEqual((orbit.packages, orbit.releases, heavy(conn)), ([], [], set()))
        self.assertIn("docs/openapi.json", surfaces.included_by(ROOT))
        self.assertIn(f"{EXPORTER}/tests/assemble.rs", surfaces.included_by(ROOT)["docs/openapi.json"])
        for path in ("docs/openapi.json", "contracts/conn-session.json"):
            with self.subTest(path):
                self.assertTrue(select(path).contracts and select(path).typescript)
        # A fixture no contract crate includes stays the API job's alone.
        self.assertFalse(select("contracts/realtime-auth.json").contracts or select("contracts/realtime-auth.json").typescript)
        # conn-me.json: orbit-hub-shared-operations' and the exporter's tests read it (conn:me is defined
        # in Rust), so it runs the contracts job too; the TypeScript bridge never names conn-me.
        self.assertIn(f"{SHARED_OPERATIONS}/tests/write_extension_contract.rs",
                      surfaces.included_by(ROOT)["contracts/conn-me.json"])
        self.assertTrue(select("contracts/conn-me.json").contracts)
        self.assertFalse(select("contracts/conn-me.json").typescript)

    def test_the_shape_proofs_run_once_per_lane(self):
        """CI's contracts job runs check-shape.sh after fetching the locked dependencies (it is
        offline), and check.py's contracts group runs it too, beside the API contract or without it."""
        import yaml
        jobs = yaml.safe_load((ROOT / ".github/workflows/conn-checks.yml").read_text())["jobs"]
        runs = [(job, step.get("run", "")) for job, spec in jobs.items() for step in spec.get("steps", [])]
        shape = [(job, run) for job, run in runs if "check-shape.sh" in run]
        self.assertEqual([job for job, _ in shape], ["contracts"])
        script = shape[0][1]
        self.assertLess(script.index("cargo fetch --locked"), script.index("hub-openapi/check-shape.sh"))
        api = " ".join(run for job, run in runs if job == "api")
        self.assertIn("contracts/check-hub-api.sh --keep-routes", api)
        label = "exporter shape proofs (hub-openapi/check-shape.sh)"
        for path, hub_api in (("contracts/Cargo.lock", False), (f"{EXPORTER}/src/lib.rs", True)):
            labels = [(s.group, s.label) for s in check.plan([path])[0]]
            self.assertEqual(any(l.startswith("contracts/check-hub-api.sh") for _, l in labels), hub_api, path)
            self.assertEqual(labels.count(("contracts", label)), 1, path)
            self.assertIn(("contracts", "fetch (check-shape.sh is offline)"), labels)
        self.assertIn(("contracts-typescript", "check.sh (export current, tsc, runtime, negatives)"), labels)

    def test_the_typescript_contract_runs_its_own_check_only(self):
        """contracts/typescript is no Cargo package: every file in it runs check.sh in the panels lane
        and nothing else (no Cargo, docs or release), and its inputs outside it run it too."""
        files = sorted(str(p.relative_to(ROOT)) for p in (ROOT / TYPESCRIPT).rglob("*")
                       if p.is_file() and "node_modules" not in p.relative_to(ROOT / TYPESCRIPT).parts)
        self.assertTrue({f"{TYPESCRIPT}/check.sh", f"{TYPESCRIPT}/bun.lock", f"{TYPESCRIPT}/package.json",
                         f"{TYPESCRIPT}/README.md", f"{TYPESCRIPT}/hub-bridge.export.ts"} <= set(files))
        for path in files:
            with self.subTest(path):
                result = select(path)
                self.assertEqual(heavy(result), {"conn-checks"})
                self.assertTrue(result.typescript)
                self.assertFalse(result.contracts or result.hub_api or result.panels
                                 or result.full or result.unknown)
                self.assertEqual(result.conn_jobs()["conn_typescript"], True)
        orbit, _ = check.selection(files)
        self.assertEqual((orbit.packages, orbit.releases, orbit.docs), ([], [], False))
        self.assertEqual(check.ci_plan.orbit_jobs(orbit), set())
        # Every file check.sh reads outside its folder selects it.
        script = (ROOT / TYPESCRIPT / "check.sh").read_text() + (ROOT / TYPESCRIPT / "export.mjs").read_text()
        self.assertIn("docs/openapi.json", script)
        for path in surfaces.TYPESCRIPT_INPUTS:
            self.assertTrue((ROOT / path).is_file(), path)
            self.assertTrue(select(path).typescript, path)
        steps, _ = selected(f"{TYPESCRIPT}/src/bridge.ts")
        self.assertEqual({g for g, _ in steps}, {"contracts-typescript"})
        self.assertIn(("contracts-typescript", "check.sh (export current, tsc, runtime, negatives)"), steps)

    def test_contract_edits_beside_unrelated_docs_neither_narrow_nor_widen(self):
        docs = ("docs/concepts/fleet-releases.mdx", "conn/docs/README.md", "contracts/README.md",
                "monorepo/README.md", "conn/apps/server/README.md", f"{EXPORTER}/PROVENANCE.md",
                f"{SHARED_OPERATIONS}/PROVENANCE.md")
        for change in (f"{SHARED_OPERATIONS}/src/lib.rs", f"{EXPORTER}/src/lib.rs", f"{EXPORTER}/check-shape.sh",
                       f"{TYPESCRIPT}/src/bridge.ts",
                       "conn/apps/server/crates/conn-hub-api/operations.txt"):
            alone = select(change)
            releases = check.selection([change])[0].releases
            for doc in docs:
                with self.subTest(change, doc=doc):
                    mixed = select(change, doc)
                    self.assertEqual(heavy(mixed), heavy(alone) | heavy(select(doc)))
                    self.assertEqual((mixed.core, mixed.typescript, mixed.contracts, mixed.hub_api),
                                     (alone.core, alone.typescript, alone.contracts, alone.hub_api))
                    self.assertFalse(mixed.full)
                    self.assertEqual(check.selection([change, doc])[0].releases, releases)

    def test_contracts_on_the_real_graphs(self):
        # A contract crate reaches its users through the real conn-server graph and runs the
        # contracts workspace and the boundary check.
        result = select("contracts/github-pr/src/lib.rs")
        self.assertTrue(result.contracts and result.server and result.server_release)
        self.assertTrue({"conn-checks", "conn-server-checks", "conn-server-ci"} <= heavy(result))
        # A contract crate no Conn workspace uses (target-notices since 2D-3 removed managed
        # mode) runs only the contracts workspace and the boundary check, and releases nothing.
        result = select("contracts/target-notices/src/lib.rs")
        self.assertTrue(result.contracts)
        self.assertFalse(result.server or result.server_release)
        self.assertEqual(heavy(result), {"conn-checks"})
        self.assertFalse(result.gpui or result.core or result.hub_api)
        # Fixtures and the API checker run the Hub API contract; a fixture conn-core crates' tests
        # read (their production clients' contract tests) runs only those packages' checks, not their users'.
        for path in ("contracts/conn-profiles.json", "contracts/realtime-auth.json", "contracts/check-hub-api.sh"):
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.hub_api)
                self.assertFalse(result.contracts or result.server or result.ios or result.gpui)
                fixture = path.endswith(".json")
                expected_core = core_test_readers(path) if fixture else set()
                if fixture:
                    self.assertIn("conn-orbit", expected_core)
                self.assertEqual(result.core, expected_core)
                self.assertEqual(heavy(result), {"conn-checks", "conn-gpui"} if expected_core else {"conn-checks"})
        # A fixture a contract crate's tests read adds the contracts job.
        result = select("contracts/conn-me.json")
        self.assertTrue(result.hub_api and result.contracts)
        self.assertFalse(result.server or result.ios)
        me_readers = core_test_readers("contracts/conn-me.json")
        self.assertIn("conn-orbit", me_readers)
        self.assertEqual(result.core, me_readers)
        self.assertEqual(heavy(result), {"conn-checks", "conn-gpui"})
        # The boundary check and its tests run the contracts job only.
        for path in ("contracts/check_boundaries.py", "contracts/test_check_boundaries.py", "contracts/Cargo.lock"):
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.contracts)
                self.assertEqual(heavy(result), {"conn-checks"})
        # Any workspace manifest or lockfile runs the boundary check.
        for path in ("Cargo.lock", "conn/Cargo.toml", "conn/apps/server/Cargo.lock", "conn/apps/gpui/Cargo.toml"):
            with self.subTest(path):
                self.assertTrue(select(path).contracts)
        self.assertEqual(select("contracts/README.md").jobs(), set())
        for paths in (["contracts/target-notices/src/lib.rs"], ["contracts/conn-me.json"],
                      ["contracts/check-hub-api.sh"], ["contracts/check_boundaries.py"],
                      ["contracts/realtime-auth.json"]):
            with self.subTest(release=paths):
                orbit, _ = check.selection(paths)
                self.assertEqual(orbit.releases, [])
        # The fixtures Orbit's inline test modules include run those crates' tests.
        orbit, _ = check.selection(["contracts/realtime-auth.json"])
        self.assertTrue({"orbit-hub", "orbit-hub-core"} <= set(orbit.packages))
        orbit, _ = check.selection(["docs/openapi.json"])
        self.assertIn("orbit-hub", orbit.releases)

    def test_hub_api_generator_inputs_and_sources_reach_every_user(self):
        """conn-orbit and conn-server use conn-hub-api by path, and its generator writes the
        library's checked-in src/. No file of the crate, nor the document the generator reads, may
        narrow to the API job; unrelated docs stay narrow; Orbit's releases stay their own."""
        import re
        api = surfaces.HUB_API
        users = {"conn-checks", "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios"}
        # The core, Desktop and Server graphs each resolve it as a path package used by both clients.
        (api_folder,) = GRAPHS.members["conn-hub-api"]
        self.assertEqual(api_folder, api)
        for ws in surfaces.PRIMARY:
            self.assertIn(api, GRAPHS.packages[ws], ws)
        self.assertTrue({"conn/crates/conn-orbit", "conn/apps/server/crates/conn-server"} <= GRAPHS.normal[api])
        # The generator's actual inputs: the files gen.rs opens, and the document its DOCUMENT names.
        generator = (ROOT / api / "src/bin/gen.rs").read_text()
        inputs = set(re.findall(r'read_text\(&root\.join\("([^"]+)"\)\)', generator))
        self.assertEqual(inputs, {"operations.txt"})
        # What it writes is the library its users build, and nothing else: no whole-document pin.
        outputs = set(re.findall(r'root\.join\("([^"]+)"\)', generator)) - inputs
        self.assertEqual(outputs, {"src/ops.rs", "src/types.rs"})
        named = re.search(r'^const DOCUMENT: &str = "([^"]+)";', generator, re.M)[1]
        self.assertEqual(os.path.normpath(f"{api}/{named}"), surfaces.HUB_API_DOCUMENT)
        # Every file on disk in the crate (new, untracked sources included), the generator and its inputs.
        files = {str(path.relative_to(ROOT)) for path in (ROOT / api).rglob("*")
                 if path.is_file() and "target" not in path.relative_to(ROOT / api).parts}
        self.assertTrue({f"{api}/src/bin/gen.rs", f"{api}/src/held_session.rs", f"{api}/tests/held_session.rs",
                         *(f"{api}/{name}" for name in inputs)} <= files)
        self.assertFalse({f"{api}/openapi.source", f"{api}/tests/openapi.sha256"} & files)
        for path in sorted(files):
            with self.subTest(path):
                result = select(path)
                self.assertEqual(heavy(result), users)
                self.assertTrue({"conn-orbit", "conn-ffi"} <= result.core)
                self.assertTrue(result.hub_api and result.server and result.gpui and result.ios)
                self.assertFalse(result.full or result.unknown)
                self.assertEqual(result.orbit_paths, set())
        # So Orbit plans nothing and releases nothing for them (one planner run for all).
        orbit, _ = check.selection(sorted(files))
        self.assertEqual((orbit.packages, orbit.releases), ([], []))
        result = select(surfaces.HUB_API_DOCUMENT)
        self.assertEqual(heavy(result), {"conn-checks"})
        self.assertTrue(result.hub_api)
        self.assertEqual(result.core, set())
        self.assertFalse(result.server or result.gpui or result.ios)
        # Orbit's API document releases the Hub alone, as before: the agent deploys independently.
        orbit, _ = check.selection([surfaces.HUB_API_DOCUMENT])
        self.assertEqual(orbit.releases, ["orbit-hub"])
        # Unrelated docs keep their own narrow selection, alone and beside the generator.
        docs = ("docs/concepts/fleet-releases.mdx", "conn/docs/README.md", "contracts/README.md",
                "monorepo/README.md", "conn/apps/ios/README.md", "conn/apps/server/README.md")
        for doc in docs:
            with self.subTest(doc):
                self.assertTrue((ROOT / doc).exists(), doc)
                narrow = select(doc)
                self.assertFalse(narrow.core or narrow.gpui or narrow.server or narrow.ios
                                 or narrow.hub_api or narrow.full, doc)
                self.assertEqual(check.selection([doc])[0].releases, [])
                mixed = select(f"{api}/src/bin/gen.rs", doc)
                self.assertEqual(heavy(mixed), users | heavy(narrow))
                self.assertEqual(mixed.core, select(f"{api}/src/bin/gen.rs").core)
                self.assertFalse(mixed.full)
                self.assertEqual(check.selection([f"{api}/src/bin/gen.rs", doc])[0].releases, [])

    def test_hub_api_users_check_it_out(self):
        """Every job its users select builds the crate, so each checkout holds all of it."""
        import yaml

        def checkouts(name):
            workflow = yaml.safe_load((ROOT / ".github/workflows" / name).read_text())
            for job in workflow["jobs"].values():
                for step in job.get("steps", []):
                    if str(step.get("uses", "")).startswith("actions/checkout@"):
                        yield (step.get("with") or {}).get("sparse-checkout")

        api = surfaces.HUB_API
        files = [f"{api}/Cargo.toml", f"{api}/src/lib.rs", f"{api}/src/held_session.rs", f"{api}/src/ops.rs",
                 f"{api}/src/types.rs", f"{api}/src/bin/gen.rs", f"{api}/operations.txt",
                 surfaces.HUB_API_DOCUMENT]
        for name in ("conn-server-checks.yml", "conn-server-ci.yml"):
            for sparse in checkouts(name):
                if sparse is None:
                    continue  # a full checkout holds every path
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

    def test_server_builds_check_out_the_whole_tree(self):
        """Every checkout that builds the Conn Server (its checks, the musl build, both release
        builds, the Conn Server archive, the signing inputs) takes the whole tree. A sparse checkout
        implies --filter=blob:none, whose promisor fetch at checkout time has no retry, and a
        partial tree would also have to list each path package the server resolves outside
        conn/apps/server."""
        import yaml

        names = ("conn-server-checks.yml", "conn-server-ci.yml", "conn-server-release.yml",
                 "conn-server-linux-build.yml", "apple-signing-inputs.yml")
        seen = 0
        for name in names:
            for job_name, job in yaml.safe_load((ROOT / ".github/workflows" / name).read_text())["jobs"].items():
                for step in job.get("steps", []):
                    if str(step.get("uses", "")).startswith("actions/checkout@"):
                        seen += 1
                        with self.subTest(name, job=job_name):
                            options = step.get("with") or {}
                            self.assertNotIn("sparse-checkout", options)
                            self.assertNotIn("sparse-checkout-cone-mode", options)
                            self.assertNotIn("filter", options)
        self.assertGreater(seen, 0)
        # The server's path packages outside conn/apps/server are in the tree.
        workspaces = ("conn-server", "conn-hub-api", "conn-decode-check")
        outside = {f for ws in workspaces for f in GRAPHS.packages[ws] if not f.startswith("conn/apps/server/")}
        self.assertEqual(outside, {SHARED_OPERATIONS, "contracts/github-pr"})
        for folder in sorted(outside):
            self.assertTrue((ROOT / folder / "Cargo.toml").is_file(), folder)

    def test_cross_workspace_users(self):
        result = select("conn/apps/server/crates/conn-ws/src/lib.rs")
        self.assertTrue({"conn-client", "conn-ffi"} <= result.core)
        self.assertTrue(result.gpui and result.server)
        result = select("conn/apps/server/fixtures/decode-check/src/main.rs")
        self.assertEqual(heavy(result), {"conn-checks"})

    def test_hub_and_agent_proto_changes_do_not_select_conn_mac(self):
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
        # Orbit's proto and hub-websockets crates are not built or read by Conn; PR #794's
        # Hub/Orbit Agent-only diff must select only Orbit checks (plus light hub_inventory).
        for paths in (pr_794_paths, ("crates/proto/src/conn.rs",), ("crates/hub-websockets/src/lib.rs",)):
            with self.subTest(paths=paths[0] if len(paths) == 1 else "pr_794"):
                result = select(*paths)
                self.assertEqual(result.core, set())
                self.assertFalse(result.gpui or result.gpui_scripts or result.ios or result.server)
                expected = {"remote-control"} if any(p.startswith("crates/proto/") for p in paths) else set()
                self.assertEqual(heavy(result), expected)
                self.assertEqual(result.jobs(), expected | {"tooling"})
                self.assertTrue(result.hub_inventory)
        orbit, conn = check.selection(pr_794_paths)
        out = check.ci_plan.outputs(orbit, conn)
        selected = json.loads(out["selected"])
        self.assertNotIn("conn-gpui", selected)
        self.assertNotIn("conn-ios", selected)
        self.assertFalse(out["conn_core"] or out["conn_mac_macos"] or out["conn_mac_scripts"])
        self.assertTrue({"rust", "rust-clippy", "nats", "macos-agent", "tooling"} <= set(selected))

        # Changes GPUI and conn-orbit really depend on still select conn-gpui.
        shared_contract = select("contracts/hub-shared-operations/src/wire.rs")
        self.assertTrue({"conn-orbit", "conn-ffi"} <= shared_contract.core and shared_contract.gpui)
        self.assertIn("conn-gpui", shared_contract.jobs())
        session_fixture = select("contracts/conn-session.json")
        self.assertTrue(session_fixture.gpui and "conn-orbit" in session_fixture.core)
        self.assertIn("conn-gpui", session_fixture.jobs())
        realtime_fixture = select("contracts/realtime-auth.json")
        realtime_readers = core_test_readers("contracts/realtime-auth.json")
        self.assertIn("conn-orbit", realtime_readers)
        self.assertEqual(realtime_fixture.core, realtime_readers)
        self.assertFalse(realtime_fixture.gpui or realtime_fixture.ios)
        self.assertIn("conn-gpui", realtime_fixture.jobs())
        orbit_realtime = select("conn/crates/conn-orbit/src/realtime.rs")
        self.assertTrue({"conn-orbit", "conn-ffi"} <= orbit_realtime.core and orbit_realtime.gpui and orbit_realtime.ios)
        self.assertIn("conn-gpui", orbit_realtime.jobs())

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
            for name in ("gpui", "server", "server_release", "hub_api", "panel_starter",
                         "overlay", "conn_docs", "ios", "tooling", "macos_ipc", "remote_control", "screen_helper", "static_php", "provider_proofs", "proofs_offline"):
                setattr(union, name, getattr(union, name) or getattr(part, name))
            union.panels |= part.panels
        reference = surfaces.everything(ROOT, "reference")
        self.assertEqual(union.jobs(), reference.jobs())
        # conn/Cargo.toml is among them, so the core runs as a whole workspace, as in the reference.
        self.assertEqual("" in union.core, "" in reference.core)
        self.assertTrue(set(reference.panels) <= union.panels)
        for name in ("gpui", "server", "server_release", "hub_api", "panel_starter",
                     "overlay", "conn_docs", "ios", "tooling", "macos_ipc", "remote_control", "screen_helper", "static_php", "provider_proofs", "proofs_offline"):
            self.assertEqual(getattr(union, name), getattr(reference, name), name)

    def test_checkout_attributes_run_every_conn_check_but_not_every_orbit_check(self):
        result = select("conn/.gitattributes")
        self.assertEqual(result.full, [])
        # Orbit's macOS app check is not Conn's: checkout attributes under conn/ do not reach it.
        self.assertEqual(result.jobs(), surfaces.everything(ROOT, "").jobs() -
                         {"tooling", "macos-ipc", "remote-control", "screen-helpers"})
        self.assertEqual(result.orbit_paths, set())

    def test_more_than_300_real_paths_are_planned_one_by_one(self):
        paths = {p for p in tracked() if p.startswith(("conn/tools/design-labs/", "conn/apps/gpui/panels/"))}
        self.assertGreater(len(paths), 300)
        result = select(*paths)
        self.assertFalse(result.full)
        # Desktop crates include some panel manifests at compile time, so those add its checks.
        self.assertEqual(heavy(result), {"conn-checks", "conn-gpui"})
        self.assertTrue(set(surfaces.panel_folders(ROOT)) <= result.panels)
        included = set(surfaces.included_by(ROOT))
        self.assertTrue(paths & included)
        self.assertEqual(heavy(select(*(paths - included))), {"conn-checks"})

    def test_server_checkout_selects_the_server_checks(self):
        """Every file conn-server-checks.yml checks out selects it (was conn-server-checks-paths)."""
        import yaml
        workflow = yaml.safe_load((ROOT / ".github/workflows/conn-server-checks.yml").read_text())
        (checkout,) = [
            step for step in workflow["jobs"]["check"]["steps"]
            if str(step.get("uses", "")).startswith("actions/checkout@")
        ]
        # The job checks out the whole tree; these are the inputs its checks read (its former
        # sparse list): rustfmt's config, every workflow for the release tools' runner rules, the
        # server, the two contracts it builds and the Hub API document `hub-api --check` reads.
        self.assertNotIn("sparse-checkout", checkout["with"])
        entries = ("/conn/rustfmt.toml", "/.github/workflows/", "/conn/apps/server/",
                   "/contracts/hub-shared-operations/", "/contracts/github-pr/", "/docs/openapi.json")
        for entry in entries:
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
                    # check.sh's `hub-api --check` reads it; the API job runs the same check.
                    self.assertTrue(result.hub_api, entry)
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
                self.assertEqual(heavy(select(path)), set() if path in prose else {"conn-ios"})
        result = select("conn/crates/conn-ffi/src/lib.rs")
        self.assertTrue({"conn-gpui", "conn-ios"} <= result.jobs())
        # conn-ffi builds from conn-ws and conn-orbit, so their changes check the Swift bindings too.
        self.assertIn("conn-ios", select("conn/apps/server/crates/conn-ws/src/lib.rs").jobs())
        self.assertIn("conn-ios", select("conn/crates/conn-orbit/src/realtime.rs").jobs())
        # Orbit-only crates under crates/proto/ do not reach conn-ffi or conn-ios.
        self.assertNotIn("conn-ios", select("crates/proto/src/conn.rs").jobs())
        self.assertNotIn("conn-ios", select("crates/proto/src/kv.rs").jobs())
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
        self.assertEqual(heavy(result), {"conn-checks"})

    def test_overlay_runner_and_suite_select_the_required_browser_run(self):
        for path in ("conn/apps/gpui/crates/conn-panel-browser/run-overlay-browser-tests.sh",
                     "conn/apps/gpui/crates/conn-panel-browser/src/overlay_browser_runner.test.mjs",
                     "conn/apps/gpui/crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs",
                     "conn/apps/gpui/crates/conn-panel-browser/src/annotator_hit_test.js"):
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

    def test_full_main_push_publishes_only_after_the_reviewed_opt_in(self):
        """A full clean main push changing all Orbit binaries, planned for real, then ci.yml's
        release jobs and Required checks simulated: with builds-main off nothing builds, and with
        the checked-in switch (on, Orbit's existing main builds) every Orbit binary builds and publishes."""
        import json as _json
        import tempfile
        from unittest.mock import patch
        import publishing
        import test_publishing
        plan = check.ci_plan
        changed = {
            "crates/hub/src/main.rs",
            "crates/agent/src/lib.rs",
            "crates/dns/src/main.rs",
            "monorepo/check.py",
        }
        orbit, selection = plan.plan_paths(ROOT, changed, "HEAD")
        self.assertEqual(orbit.releases, ["orbit-hub", "orbit-agent", "orbit-dns"])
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
        for path, built in (("crates/hub/src/main.rs", {"release-binaries", "publish"}),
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
        # The suite, and the Hub caller scan, which reads every script below conn/apps/server.
        self.assertEqual([(s.group, s.label) for s in steps if s.group != "hub-inventory"],
                         [("conn-server-release-tools", "release tools")])
        self.assertEqual({s.group for s in steps}, {"conn-server-release-tools", "hub-inventory"})
        (suite,) = [s for s in steps if s.group == "conn-server-release-tools"]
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

    def test_the_sdk_lock_builds_and_releases_the_hub_that_carries_its_version(self):
        """orbit-provider-releases embeds the SDK version Conn Server locks, so the deployed Hub follows it."""
        sdk = "conn/apps/server/helpers/sdk-host/package-lock.json"
        orbit, selection = check.ci_plan.plan_paths(ROOT, {sdk})
        out = check.ci_plan.outputs(orbit, selection)
        self.assertFalse(out["full"])
        self.assertFalse(out["core_yaml_nightly"])
        self.assertTrue({"orbit-provider-releases", "orbit-hub"} <= set(orbit.packages))
        self.assertNotIn("orbit-agent", orbit.packages)
        self.assertTrue({"rust", "rust-clippy", "conn-server-checks", "conn-server-ci"} <= set(json.loads(out["selected"])))
        self.assertEqual(json.loads(out["releases"]), ["orbit-hub"])
        self.assertEqual(check.ci_plan.releases_only(ROOT, {sdk}), ["orbit-hub"])
        self.assertTrue(out["conn_server_release"])

    def test_provider_proofs_plan_every_suite_in_their_folder(self):
        suites = {p.parent.name for p in (ROOT / "tools/provider-proofs").glob("*/test_check.py")}
        self.assertEqual(suites, set(check.PROVIDER_PROOF_SUITES))
        steps, _ = check.plan(["tools/provider-proofs/managed-cli/check.py"])
        self.assertEqual({(s.group, s.argv[-1]) for s in steps},
                         {("provider-proofs", f"tools/provider-proofs/{name}") for name in suites})

    def test_swift_ipc_static_php_and_the_nightly_updater_plan_their_checks(self):
        """Real graphs: each path plans its own check, locally as in CI, and nothing unrelated."""
        def labels(*paths):
            steps, _ = check.plan(list(paths))
            return {(s.group, s.label) for s in steps}, steps
        found, steps = labels("apps/macos/Sources/OrbitCore/Models.swift")
        # The app's sources hold Hub callers: the light caller scan runs beside its own check.
        self.assertEqual({f for f in found if f[0] != "hub-inventory"},
                         {("orbit-macos", "OrbitCore IPC tests and onboarding state")})
        self.assertIn(("hub-inventory", "callers"), found)
        self.assertEqual(steps[0].argv, ["apps/macos/scripts/test-ipc.sh"])
        self.assertEqual(steps[0].kind, "platform")
        self.assertEqual(heavy(select("apps/macos/Sources/OrbitCore/Models.swift")), {"macos-ipc"})
        found, _ = labels("tools/static-php/test_build.py")
        self.assertEqual(found, {("static-php", "pins name their definition"), ("static-php", "build and proof script tests")})
        found, steps = labels("proofs/lib/world.ts")
        self.assertEqual(found, {("proofs", "offline proof tests"), ("proofs", "proof fixture tests")})
        self.assertEqual(steps[0].argv, ["bun", "test", "./proofs/offline/"])
        found, steps = labels("crates/core-yaml/src/bin/nightly/main.rs")
        # Remote Control checks the entire core-yaml folder, including nightly sources.
        self.assertEqual({f for f in found if f[0] != "hub-inventory"},
                         {("orbit-core-yaml-nightly", "clippy"), ("orbit-core-yaml-nightly", "test"),
                          ("remote-control", "fmt"), ("remote-control", "clippy"), ("remote-control", "test")})
        steps = [s for s in steps if s.group == "orbit-core-yaml-nightly"]
        self.assertTrue(all({"--features", "nightly", "core-yaml-nightly"}
                            <= set(s.argv) and "run" not in s.argv for s in steps))
        orbit, selection = check.ci_plan.plan_paths(ROOT, {"crates/core-yaml/src/bin/nightly/main.rs"})
        out = check.ci_plan.outputs(orbit, selection)
        self.assertEqual((json.loads(out["selected"]), out["releases"], out["nats_packages"], out["macos_agent"],
                          out["tooling_checks"], out["hub_inventory"]),
                         (["lint", "remote-control", "rust", "rust-clippy", "tooling"], "[]", "", False, False, True))
        # The library stays conservative (its dependents and both binaries) and runs the updater's check.
        orbit, selection = check.ci_plan.plan_paths(ROOT, {"crates/core-yaml/src/lib.rs"})
        out = check.ci_plan.outputs(orbit, selection)
        self.assertTrue(out["core_yaml_nightly"] and out["macos_agent"])
        self.assertEqual(json.loads(out["releases"]), ["orbit-hub", "orbit-agent"])
        # Mixed: each check once.
        found, _ = labels("apps/macos/Tests/OrbitCoreTests/ModelsTests.swift", "tools/static-php/build.py",
                          "crates/core-yaml/src/bin/nightly/tests.rs")
        self.assertEqual({g for g, _ in found},
                         {"orbit-macos", "static-php", "orbit-core-yaml-nightly", "hub-inventory", "remote-control"})

    def test_the_root_conn_json_offers_conns_actions_in_conn(self):
        """Conn Desktop reads conn.json only at the opened root. The combined repository's root offers Conn's two
        actions, run from conn/ (its toolchain and .cargo/config.toml), and keeps Orbit's project identity: no
        project-level iconPath. conn/conn.json stays as it is for a checkout opened at conn/."""
        import json as _json
        conn = _json.loads((ROOT / "conn/conn.json").read_text())
        root = _json.loads((ROOT / "conn.json").read_text())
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
        for path in ("conn.json", "conn/conn.json"):
            with self.subTest(path):
                result = select(path)
                self.assertFalse(result.full)
                self.assertTrue(result.tooling)
        # Conn's parser test includes conn/conn.json, so it also checks the shared core.
        self.assertIn("conn-state", select("conn/conn.json").core)

    def test_the_prose_exemptions_are_no_checks_input(self):
        """monorepo/README.md, the iPhone app's standalone prose and the skills' Markdown select
        nothing, so nothing may read them: no Xcode target or project file, no compile-time include,
        no CI definition or check script, and neither docs site."""
        # Every tracked file the patterns match, whatever they are now; none at all is fine.
        prose = sorted(p for p in tracked() if surfaces.is_prose(p))
        ios = ROOT / "conn/apps/ios"
        import yaml
        spec = yaml.safe_load((ios / "project.yml").read_text())
        sources = {(s["path"] if isinstance(s, dict) else s) for target in spec["targets"].values()
                   for s in (target.get("sources") or [])}
        project = (ios / "Conn.xcodeproj/project.pbxproj").read_text()
        self.assertNotIn(".md", project)
        workspace = WORKSPACE
        # Check definitions and scripts that could open one. The selector and these tests name them
        # to exempt them, check.py names the iPhone README only in a comment, and thread-qa's lab
        # only in an error message (asserted below).
        readers = [p for p in tracked() if p.startswith((".github/", "monorepo/", "tools/ci-plan/",
                                                         "conn/apps/ios/scripts/", "contracts/"))
                   and not p.endswith(".md") and p not in {
                       "tools/ci-plan/surfaces.py", "tools/ci-plan/test_surfaces.py",
                       "monorepo/check.py", "monorepo/test_check.py", "conn/apps/ios/scripts/thread-qa/lab.py",
                       # The naming audit reads every file, in the lint job that no selection skips.
                       "contracts/naming-exceptions.json"}]
        site = [(ROOT / "docs/docs.json").read_text(), (ROOT / "conn/docs/docs.json").read_text()]
        contents = {file: (ROOT / file).read_text(errors="replace") for file in readers}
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
                    self.assertNotIn(path, contents[file], file)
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


class HubInventorySelection(unittest.TestCase):
    """The light Hub inventory (tooling) runs on everything it, the caller scan and the gate's name
    check read; the API job on the inventory's tools and the gate scripts; a fixture's Rust readers
    in Conn run their own checks. On the real tree and graphs."""

    def test_fixture_only_changes_select_their_runtime_readers(self):
        # contracts/conn-session.json: conn-orbit's held-session tests and Desktop's conn-app tests
        # read it at run time from CARGO_MANIFEST_DIR; the iPhone mock's test runs in the API job.
        result = select("contracts/conn-session.json")
        session_readers = core_test_readers("contracts/conn-session.json")
        self.assertIn("conn-orbit", session_readers)
        self.assertEqual(result.core, session_readers)
        self.assertTrue(result.gpui and result.hub_api and result.contracts and result.typescript)
        self.assertFalse(result.ios or result.server or result.full or result.unknown)
        self.assertEqual(result.jobs(), {"conn-checks", "conn-gpui", "tooling"})
        steps, info = selected("contracts/conn-session.json")
        self.assertIn(("conn-core", "test"), steps)
        self.assertEqual(info["conn_core"], sorted(session_readers))
        self.assertIn(("conn-desktop", "test"), steps)
        self.assertEqual(info["orbit_releases"], [])
        # Every file outside conn/ that a Conn crate includes or reads at a fixed path selects that
        # crate's check: its own tests for a test read, its users for a build input.
        readers = surfaces.included_by(ROOT)
        tests_only = surfaces.test_readers(ROOT)
        crossing = {target: {s for s in sources if s.startswith("conn/")} for target, sources in readers.items()
                    if not target.startswith("conn/") and (ROOT / target).is_file()}
        crossing = {t: s for t, s in crossing.items() if s}
        self.assertTrue({"contracts/conn-session.json", "contracts/conn-me.json", "contracts/conn-profiles.json",
                         "contracts/realtime-auth.json", "contracts/hub-shared-operations/tests/instance-wake.json"}
                        <= set(crossing), sorted(crossing))
        for target, sources in sorted(crossing.items()):
            result = select(target)
            for source in sorted(sources):
                with self.subTest(target, source=source):
                    ws = next(w for w in surfaces.CONN_WORKSPACES if surfaces.under(source, w.dir))
                    package = GRAPHS.package_of(ws.key, source)
                    self.assertIsNotNone(package, source)
                    name = GRAPHS.members["conn-core"].get(package)
                    if name:
                        self.assertIn(name, result.core)
                    elif package in GRAPHS.members["conn-desktop"]:
                        self.assertTrue(result.gpui)
                    elif package in GRAPHS.members["conn-server"]:
                        self.assertTrue(result.server)
                    else:
                        self.assertTrue(result.hub_api, package)
                    self.assertFalse(result.full)
            if all(s in tests_only.get(target, ()) for s in sources) and target.startswith("contracts/"):
                with self.subTest(target, release=True):
                    self.assertEqual(check.selection([target])[0].releases, [])

    def test_the_caller_scan_mirror_and_every_scanned_file(self):
        caller_mod = load_module("contracts/hub-inventory/callers.py")
        self.assertEqual(surfaces.CALLER_SUFFIXES, caller_mod.SUFFIXES)
        self.assertEqual(surfaces.CALLER_SKIP_DIRS, caller_mod.SKIP_DIRS)
        data = json.loads((ROOT / surfaces.CALLERS_DATA).read_text())
        self.assertEqual(tuple(data["roots"]), surfaces.CALLER_ROOTS)
        self.assertEqual(surfaces.caller_roots(ROOT), surfaces.CALLER_ROOTS)
        # Every file the scan opens now, every file a row or classification names, and its data.
        _, _, _, sites = self.real_inventory()
        named = set(caller_mod.inputs(ROOT))
        self.assertTrue(sites and named)
        for path in sorted(sites | named):
            with self.subTest(path):
                self.assertTrue(surfaces.hub_inventory_input(path, ROOT), path)
        # And every tracked file the scan would open (a call added to any of them is found).
        for path in sorted(tracked()):
            parts = PurePosixPath(path)
            if not any(surfaces.under(path, r) for r in data["roots"]) or \
                    any(p in caller_mod.SKIP_DIRS for p in parts.parts) or parts.suffix not in caller_mod.SUFFIXES or \
                    (parts.suffix == ".json" and parts.name != "conn-panel.json"):
                continue
            with self.subTest(path):
                self.assertTrue(surfaces.hub_inventory_input(path, ROOT), path)

    @staticmethod
    @cache
    def real_inventory():
        # Trace what contracts/hub_inventory.py and the joined caller scan open on this tree.
        import builtins
        import pathlib
        opened, sites = set(), set()
        real_open, real_read = builtins.open, pathlib.Path.read_text

        @cache
        def record(path):
            try:
                rel = Path(path).resolve().relative_to(ROOT).as_posix()
            except (ValueError, TypeError, OSError):
                return
            if (ROOT / rel).is_file():
                opened.add(rel)

        def traced_open(file, *args, **kwargs):
            record(file)
            return real_open(file, *args, **kwargs)

        def traced_read(self, *args, **kwargs):
            record(self)
            return real_read(self, *args, **kwargs)

        inventory = check.load_inventory_module()
        callers = inventory.load_callers(ROOT)
        scan = callers.scan

        def traced_scan(root, data):
            results = scan(root, data)
            sites.update(site["file"] for site in results)
            return results

        with patch.object(builtins, "open", traced_open), patch.object(pathlib.Path, "read_text", traced_read), \
                patch.object(inventory, "load_callers", return_value=callers), patch.object(callers, "scan", traced_scan):
            joined, problems = inventory.build(ROOT, ROOT / "docs/openapi.json", None, True)
        return inventory, (joined, problems), opened, sites

    def test_every_file_the_inventory_opens_selects_it(self):
        _, (_, problems), opened, _ = self.real_inventory()
        self.assertEqual(problems, [])
        self.assertTrue({"docs/openapi.json", "contracts/hub-inventory/inventory.json",
                         "conn/apps/server/crates/conn-hub-api/tests/release-2214.txt",
                         "conn/apps/server/crates/conn-hub-api/operations.txt",
                         "contracts/typescript/export.mjs", "contracts/hub-inventory/callers.json"} <= opened)
        self.assertTrue(any(p.startswith("crates/ext-") for p in opened))
        missed = sorted(p for p in opened if not surfaces.hub_inventory_input(p, ROOT))
        self.assertEqual(missed, [])

    def test_inventory_and_gate_changes_reach_the_api_job_and_release_nothing(self):
        api = "conn/apps/server/crates/conn-hub-api"
        for path in ("contracts/hub_inventory.py", "contracts/test_hub_inventory.py",
                     "contracts/hub-inventory/inventory.json", "contracts/hub-inventory/callers.json",
                     "contracts/hub-inventory/callers.py", "contracts/hub-inventory/test_callers.py",
                     "contracts/hub-inventory/test_production_hub.py",
                     "contracts/check-hub-api.sh", "contracts/check-hub-negative.sh",
                     "contracts/check-hub-lib.sh", surfaces.CATALOGUE_EXPORT, f"{api}/tests/release-2214.txt"):
            with self.subTest(path):
                self.assertTrue((ROOT / path).is_file(), path)
                result = select(path)
                self.assertTrue(result.hub_api and result.hub_inventory)
                self.assertFalse(result.full or result.unknown)
                orbit, _ = check.selection([path])
                self.assertEqual(orbit.releases, [])
        # The router's export test runs with Orbit's Hub tests too (a test file: no release).
        orbit, _ = check.selection([surfaces.CATALOGUE_EXPORT])
        self.assertIn("orbit-hub", orbit.packages)
        # It is registered inside the test-only module api/tests.rs, so its registration releases nothing
        # either; the production module that holds `mod tests;` still releases the Hub as before.
        self.assertTrue(surfaces.CATALOGUE_EXPORT.startswith("crates/hub/src/api/tests/"))
        self.assertRegex((ROOT / "crates/hub/src/api/tests.rs").read_text(), r"(?m)^mod route_inventory_tests;$")
        self.assertNotIn("route_inventory_tests", (ROOT / "crates/hub/src/api/mod.rs").read_text())
        registration, _ = check.selection(["crates/hub/src/api/tests.rs", surfaces.CATALOGUE_EXPORT])
        self.assertEqual(registration.releases, [])
        self.assertIn("orbit-hub", registration.packages)
        self.assertNotEqual(check.selection(["crates/hub/src/api/mod.rs"])[0].releases, [])
        # Steps: the API contract and the light inventory, not the tooling job's own checks.
        steps, _ = selected("contracts/hub-inventory/callers.json")
        groups = {g for g, _ in steps}
        self.assertTrue({"api-contract", "hub-inventory"} <= groups)
        self.assertNotIn("tooling", groups)
        self.assertIn(("hub-inventory", "gate test names"), steps)

    def test_a_renamed_gate_test_in_the_hub_or_conn_orbit_selects_the_name_check_by_path(self):
        problems, files = gate_names.problems_and_files(ROOT)
        self.assertEqual(problems, [])
        self.assertEqual(files, set(surfaces.GATE_TEST_FILES))
        for path in ("crates/hub/src/api/hub.rs", "crates/hub/src/api/tests/route_inventory_tests.rs",
                     "crates/hub-core/src/api/operations.rs", "conn/crates/conn-orbit/src/fleet.rs",
                     "conn/crates/conn-orbit/src/held_session/tests.rs",
                     "conn/apps/server/crates/conn-hub-api/tests/pin.rs",
                     "conn/apps/ios/scripts/thread-inventory-hub.test.mjs"):
            with self.subTest(path):
                self.assertIn(path, surfaces.GATE_TEST_FILES)
                result = select(path)
                self.assertTrue(result.hub_inventory)
                self.assertIn("tooling", result.jobs())
                self.assertFalse(result.full)

    def test_conn_orbit_negative_proof_readers_run_the_negative_proofs(self):
        orbit = "conn/crates/conn-orbit"
        negative = (ROOT / "contracts/check-hub-negative.sh").read_text()
        # The conn-orbit tests the proofs run (conn_orbit_fixture_tests), resolved to the files that define
        # them, and the production source the proofs edit (m's fleet.rs).
        tests = gate_names.ARRAY.search(negative[negative.index("conn_orbit_fixture_tests=("):])[2].split()
        self.assertIn("held_session::tests::pending_accepted_completed_then_ready", tests)
        defining = set()
        for name in tests:
            files = gate_names.resolve(ROOT, name)
            self.assertEqual(len(files), 1, name)
            defining |= set(files)
        anchors = {target for target, _ in gate_names.expected(ROOT)["anchors"] if target.startswith(orbit + "/")}
        self.assertEqual(anchors, {f"{orbit}/src/fleet.rs"})
        # The production readers those tests drive: the clients the script names, the held-session
        # machine and the transport every one of them sends through.
        readers = set()
        for symbol in ("pub struct OrbitProfileClient", "pub struct OrbitFleetClient", "pub async fn wake_instance",
                       "pub struct OrbitHeldSession", "pub async fn read_held_session<",
                       "pub trait HubTransport"):
            hits = [p.relative_to(ROOT).as_posix() for p in (ROOT / orbit / "src").rglob("*.rs")
                    if symbol in p.read_text()]
            self.assertEqual(len(hits), 1, (symbol, hits))
            readers |= set(hits)
        expected = defining | anchors | readers
        listed = {p.relative_to(ROOT).as_posix() for p in (ROOT / orbit / "src").rglob("*.rs")
                  if surfaces.negative_proof_reader(p.relative_to(ROOT).as_posix())}
        self.assertEqual(listed, expected)
        self.assertEqual(listed, {f"{orbit}/src/{f}" for f in ("fleet.rs", "hub.rs", "held_session.rs",
                                                                "held_session/tests.rs", "profile.rs", "realtime.rs")})
        # Each is a module of conn-orbit's library on the real module tree and Cargo graph.
        lib = (ROOT / orbit / "src/lib.rs").read_text()
        for stem in ("fleet", "hub", "held_session", "profile", "realtime"):
            self.assertIn(f"pub mod {stem};", lib)
        self.assertRegex((ROOT / orbit / "src/held_session.rs").read_text(), r"(?m)^mod tests;$")
        for path in sorted(listed):
            self.assertEqual(GRAPHS.package_of("conn-core", path), orbit, path)
        # A change to any of them (or a new held-session module) runs the API job, whose negative proofs
        # build and run them, with conn-orbit's own check, and releases nothing.
        for path in (*sorted(listed), f"{orbit}/src/held_session/flow.rs"):
            with self.subTest(path):
                result = select(path)
                self.assertTrue(result.hub_api, path)
                self.assertIn("conn-checks", result.jobs())
                self.assertTrue(result.core)
                self.assertFalse(result.full or result.unknown)
                self.assertEqual(check.selection([path])[0].releases, [])
        steps, _ = selected(f"{orbit}/src/held_session.rs")
        self.assertIn(("api-contract", "contracts/check-hub-api.sh (served document to generated client)"),
                      steps)
        # Focused: the rest of conn-orbit runs its own checks, not the API job.
        for path in (f"{orbit}/src/board.rs", f"{orbit}/src/tasks.rs", f"{orbit}/src/lib.rs"):
            with self.subTest(path):
                result = select(path)
                self.assertFalse(result.hub_api, path)
                self.assertTrue(result.core)

    def test_inventory_prose_stays_scoped(self):
        for doc in ("contracts/hub-inventory/README.md", "contracts/hub-inventory/callers.md",
                    "contracts/README.md", "monorepo/README.md"):
            with self.subTest(doc):
                self.assertTrue((ROOT / doc).is_file(), doc)
                result = select(doc)
                self.assertEqual(result.jobs(), set())
                self.assertFalse(result.full or result.hub_inventory)
                self.assertEqual(check.selection([doc])[0].releases, [])
                for change in ("contracts/hub-inventory/callers.json", "contracts/conn-session.json"):
                    alone, mixed = select(change), select(change, doc)
                    self.assertEqual((mixed.jobs(), mixed.core, mixed.hub_api, mixed.hub_inventory),
                                     (alone.jobs(), alone.core, alone.hub_api, alone.hub_inventory))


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
        # conn-hub-api is its own workspace, but the generator writes the library that
        # conn-orbit and conn-server build: an input change runs the contract and their checks.
        steps, info = selected("conn/apps/server/crates/conn-hub-api/operations.txt")
        self.assertIn(("api-contract", "contracts/check-hub-api.sh (served document to generated client)"), steps)
        self.assertIn(("api-contract", "operations against docs/openapi.json"), steps)
        self.assertTrue({"conn-checks", "conn-gpui", "conn-server-checks", "conn-server-ci", "conn-ios"}
                        <= set(info["jobs"]), info["jobs"])
        step = next(s for s in check.plan(["conn/apps/server/crates/conn-hub-api/operations.txt"])[0]
                    if s.label.startswith("contracts/check-hub-api.sh"))
        self.assertEqual((step.cwd, step.argv), (".", ["contracts/check-hub-api.sh"]))

    def test_mixed_api_change_selects_both_products(self):
        steps, info = selected("docs/openapi.json", "conn/apps/server/crates/conn-hub-api/src/types.rs")
        groups = {g for g, _ in steps}
        self.assertTrue({"orbit-docs", "api-contract", "orbit"} <= groups)

    def test_panel_change_checks_that_panel_and_stages_no_bundle(self):
        steps, info = selected("conn/apps/gpui/panels/linked-items/src/lib/diff.ts")
        self.assertEqual(info["panels"], ["apps/gpui/panels/linked-items"])
        for script in ("install", "typecheck", "test", "build"):
            self.assertIn(("conn-panels", f"apps/gpui/panels/linked-items: {script}"), steps)
        # Conn.app ships no panels, so nothing stages them.
        self.assertFalse(any("stage" in label or "bundle" in label for _, label in steps), steps)

    def test_panel_scripts_find_the_pinned_bun_first(self):
        os.environ["CONN_BUN"] = "/opt/bun-pinned/bin/bun"
        try:
            steps, _ = check.plan(["conn/apps/gpui/panels/linked-items/src/lib/diff.ts"])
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


class ScreenHelper(unittest.TestCase):
    def test_linux_reports_swift_as_inapplicable(self):
        with patch.object(check, "IS_MAC", False):
            steps, _ = check.plan([surfaces.SCREEN_HELPER + "/Package.swift"], graphs=GRAPHS, workspace=WORKSPACE)
            remote = [s for s in check.task_check_profile(steps) if s.group == "remote-control"]
            swift, = [s for s in remote if s.cwd == "."]
            self.assertEqual(swift.argv, ["swift", "test", "--package-path", surfaces.SCREEN_HELPER])
            self.assertEqual((swift.needs, swift.kind), ("macos", "platform"))
            with patch.object(check, "run_program", return_value=(0, [])) as run:
                code, out, results = StrictRun.run_steps(self, remote)
            self.assertEqual(code, 0, out)
            self.assertEqual([call.args[0].label for call in run.call_args_list], ["fmt", "clippy"])
            self.assertEqual(results[-1], (swift.label, "inapplicable"))


class TaskCheckProfile(unittest.TestCase):
    """--task-check, monorepo/task-check.sh's profile: the steps hosted CI runs on parallel runners are skipped
    with a reason; every other step, and plan and run without the flag, are unchanged."""

    HUB_API = "contracts/check-hub-api.sh (served document to generated client)"
    DOCUMENT_DIFF = ("docs/openapi.json", "crates/hub/src/app.rs")

    @classmethod
    def setUpClass(cls):
        # The Node version probe is invariant across these plan/run comparisons.
        import copy
        template = check.typescript_steps()
        patcher = patch.object(check, "typescript_steps", lambda: copy.deepcopy(template))
        patcher.start()
        cls.addClassCleanup(patcher.stop)

    def setUp(self):
        # The Linux profile on any host; MacTaskCheckProfile covers a Mac's.
        for name, value in (("IS_LINUX", True), ("IS_MAC", False)):
            patcher = patch.object(check, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def profiled(self, *paths):
        steps, _ = check.plan(list(paths), graphs=GRAPHS, workspace=WORKSPACE)
        check.task_check_profile(steps)
        kept = {(s.group, s.label) for s in steps if not s.deferred}
        deferred = {(s.group, s.label) for s in steps if s.deferred}
        self.assertEqual({s.deferred for s in steps if s.deferred} - {check.DEFERRED_REASON}, set())
        return kept, deferred

    def cli_steps(self, *paths, task_check=True):
        # Exercise both entry points without starting any product builds.
        flags = ["--task-check"] if task_check else []
        with patch.object(check, "print_plan") as show, patch.object(check, "run_steps", return_value=0) as run:
            self.cli("plan", *flags, "--paths", *paths)
            self.cli("run", *flags, "--strict", "--paths", *paths)
        steps, info = show.call_args.args
        self.assertGreaterEqual(info.pop("plan_seconds"), 0)
        self.assertEqual(run.call_args.args[0], steps)
        if task_check:
            self.assertEqual(info["deferred"], [f"[{s.group}] {s.label}" for s in steps if s.deferred])
        return steps, info

    def test_linux_nextest_is_bounded_and_only_selected_doctests_run(self):
        packages = ["orbit-agent", "orbit-proto"]
        with patch.object(check.shutil, "which", return_value="/tools/cargo-nextest"):
            ordinary, docs = check.orbit_tests(packages, ["orbit-proto"])
            self.assertEqual(ordinary.argv, ["dev/cargo.sh", "nextest", "run", "--locked", "--profile", "ci",
                                             "--test-threads", "4", "--no-tests=pass", "-p", "orbit-agent", "-p", "orbit-proto"])
            self.assertEqual(docs.argv, ["dev/cargo.sh", "test", "--locked", "--doc", "-p", "orbit-proto"])
            self.assertEqual(check.orbit_tests(packages, []), [ordinary])
            proof, = check.orbit_tests([check.ci_plan.PROOF], [])
            self.assertIn("--ignore-default-filter", proof.argv)

    def test_absent_nextest_skips_empty_doctest_pass_even_for_binary_only_packages(self):
        with patch.object(check.shutil, "which", return_value=None):
            agent, = check.orbit_tests(["orbit-agent"], [], WORKSPACE)
            self.assertEqual(agent.argv, ["dev/cargo.sh", "test", "--locked", "-p", "orbit-agent",
                                          "--lib", "--bins", "--tests"])
            hub, = check.orbit_tests(["orbit-hub"], [], WORKSPACE)
            self.assertEqual(hub.argv, ["dev/cargo.sh", "test", "--locked", "-p", "orbit-hub",
                                            "--bins", "--tests"])
            _, docs = check.orbit_tests(["orbit-agent", "orbit-proto"], ["orbit-proto"], WORKSPACE)
            self.assertEqual(docs.argv, ["dev/cargo.sh", "test", "--locked", "--doc", "-p", "orbit-proto"])

    def test_empty_nextest_runs_doctests_but_failure_stops_without_retry(self):
        with tempfile.TemporaryDirectory() as folder:
            cargo = Path(folder) / "cargo"
            nextest = Path(folder) / "cargo-nextest"
            cargo.write_text('#!/bin/sh\necho "$*" >> "$LOG"\n[ "$1" != nextest ] || exec cargo-nextest "$@"\n')
            nextest.write_text("""#!/bin/sh
case " $* " in
    *" --no-tests=pass "*) exit "$TEST_STATUS" ;;
    *) exit 4 ;;
esac
""")
            for tool in (cargo, nextest):
                tool.chmod(0o755)
            log = Path(folder) / "invocations"
            with patch.dict(os.environ, PATH=folder, LOG=str(log)), patch.object(check, "orbit_cargo", return_value=(str(cargo),)):
                steps = check.orbit_tests(["orbit-proto"], ["orbit-proto"])
                self.assertIn("--no-tests=pass", steps[0].argv)
                for status in (0, 100):
                    with self.subTest(status=status), patch.dict(os.environ, TEST_STATUS=str(status)):
                        log.write_text("")
                        code, out, document = self.strict_run(steps, task_check=False)
                        self.assertEqual((code, document["steps"][0]["exit_code"]), (int(status != 0), status), out)
                        expected = [" ".join(steps[0].argv[1:]), "test --locked --doc -p orbit-proto"]
                        self.assertEqual(log.read_text().splitlines(), expected)

    def test_conn_cargo_flags_preserve_inherited_flags_without_printing_them(self):
        for tools in ((), ("mold",), ("mold", "ld.mold")):
            with self.subTest(tools=tools), tempfile.TemporaryDirectory() as folder, \
                    patch.dict(os.environ, PATH=folder, RUSTFLAGS="synthetic-private"):
                for name in tools:
                    (Path(folder) / name).symlink_to(shutil.which("true", path=os.defpath))
                server, _ = check.plan(["conn/apps/server/src/main.rs", "conn/crates/conn-orbit/src/lib.rs"],
                                       graphs=GRAPHS, workspace=WORKSPACE)
                fixture, _ = check.plan(["conn/apps/server/fixtures/decode-check/src/lib.rs"],
                                        graphs=GRAPHS, workspace=WORKSPACE)
                ffi, _ = check.plan(["conn/crates/conn-ffi/src/lib.rs"], graphs=GRAPHS, workspace=WORKSPACE)
                rust = [s for s in server if s.group == "conn-core" or s.argv[0] == "tools/check.sh"]
                self.assertEqual({s.group for s in rust}, {"conn-server", "conn-core"})
                decode, = [s for s in fixture if s.group == "conn-decode-check"]
                bindings, = [s for s in ffi if s.label == "UniFFI bindings current"]
                core_test, = [s for s in ffi if s.group == "conn-core" and s.label == "test"]
                self.assertEqual(bindings.env, core_test.env)
                rust.extend([decode, bindings, core_test])
                for step in rust:
                    self.assertNotIn("CARGO_PROFILE_DEV_DEBUG", step.env)
                    self.assertNotIn("CARGO_PROFILE_TEST_DEBUG", step.env)
                    self.assertEqual(step.env["CARGO_INCREMENTAL"], "0")
                    if "ld.mold" in tools:
                        self.assertEqual(step.env["RUSTFLAGS"],
                                         f"synthetic-private -C link-arg=-fuse-ld=mold -C link-arg=-B{folder}")
                    else:
                        self.assertNotIn("RUSTFLAGS", step.env)
                with patch.object(check, "run_program", return_value=(0, [])), \
                        patch.object(check, "missing_tool", return_value=""):
                    code, out, document = self.strict_run(rust)
                self.assertEqual(code, 0)
                self.assertNotIn("synthetic-private", out + json.dumps(document))

    def test_conn_cargo_env_scopes_mold_to_linux_gnu_and_avoids_double_appending(self):
        clear = {
            "RUSTFLAGS": "",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "",
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "",
        }
        with tempfile.TemporaryDirectory() as folder:
            for name in ("mold", "ld.mold"):
                (Path(folder) / name).symlink_to(shutil.which("true", path=os.defpath))
            expected = f"-C link-arg=-fuse-ld=mold -C link-arg=-B{folder}"
            for arch, var in (
                ("x86_64", "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"),
                ("aarch64", "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"),
            ):
                with self.subTest(arch=arch), patch.object(check.platform, "machine", return_value=arch):
                    with patch.dict(os.environ, {**clear, "PATH": folder}):
                        env = check.conn_cargo_env()
                        self.assertEqual(env, {"CARGO_INCREMENTAL": "0", var: expected})
                    with patch.dict(os.environ, {**clear, "PATH": folder, var: expected}):
                        self.assertEqual(check.conn_cargo_env(), {"CARGO_INCREMENTAL": "0"})
                    with patch.dict(os.environ, {**clear, "PATH": folder, var: "-C debuginfo=1"}):
                        self.assertEqual(check.conn_cargo_env(),
                                         {"CARGO_INCREMENTAL": "0", var: f"-C debuginfo=1 {expected}"})
                    with patch.dict(os.environ, {**clear, "PATH": folder, "RUSTFLAGS": "-C link-arg=-fuse-ld=lld"}):
                        self.assertEqual(check.conn_cargo_env(), {"CARGO_INCREMENTAL": "0"})

    def test_planning_timing_fits_task_report_limits(self):
        steps = [check.Step("t", "test", ".", ["true"])] * 65
        with patch.object(check, "run_program", return_value=(0, [])):
            code, out, report = self.strict_run(steps)
        self.assertEqual(code, 0)
        self.assertIn("PLAN  selected checks in", out)
        self.assertEqual(len(report["steps"]), 64)
        timing = report["steps"][0]
        self.assertEqual((timing["group"], timing["step"]), ("task-check", "plan"))
        self.assertGreaterEqual(timing["seconds"], 0)
        self.assertLessEqual(len(json.dumps(report, indent=2)) + 1, 256 * 1024)

    def assert_owners(self, paths, steps, expected):
        """For this very diff, a skipped owner must fail the real pull-request gate."""
        import test_publishing
        sel = select(*paths)
        orbit = check.ci_plan.plan(WORKSPACE, None, sel.orbit_paths, bool(sel.full))
        outputs = check.ci_plan.outputs(orbit, sel)
        needs = test_publishing.simulate_ci(outputs, event="pull_request")
        self.assertEqual(test_publishing.required(needs, outputs, event="pull_request"), [])
        owners = set()
        for step in steps:
            if not step.deferred:
                continue
            self.assertTrue(step.deferred.startswith(check.DEFERRED_REASON), step)
            job, flag = {
                "hub-inventory": ("tooling", "hub_inventory"),
                "orbit-docs": ("docs", "docs"),
                "provider-proofs": ("tooling", "provider_proofs"),
                "conn-core": ("conn-gpui", "conn_core"),
                "conn-server": (("conn-server-ci", "conn_server_release") if step.label == "musl release build"
                                else ("conn-server-checks", "conn_server")),
                "conn-server-release-tools": ("conn-server-checks", "conn_server"),
                "conn-ios": ("conn-ios", "conn_ios_rust" if step.label == "UniFFI bindings current" else "conn_ios"),
                "api-contract": ("conn-checks", "conn_hub_api"),
                "contracts": ("conn-checks", "conn_contracts"),
                "remote-control": ("remote-control", None),
                "orbit-core-yaml-nightly": ("rust", "core_yaml_nightly"),
                "orbit": (("nats", "nats_packages") if step.label == "live NATS tests" else
                          ("rust-clippy" if "clippy" in step.label else "rust", "rust")),
            }[step.group]
            if flag is not None:
                self.assertTrue(outputs[flag], (paths, step))
            else:
                self.assertIn(job, json.loads(outputs["selected"]), (paths, step))
            if step.group == "orbit":
                for i, arg in enumerate(step.argv):
                    if arg == "-p":
                        self.assertIn(step.argv[i + 1], outputs["packages"].split())
            owners.add(job)
        self.assertTrue(expected <= owners, (paths, owners))
        for job in owners:
            broken = {**needs, job: {"result": "skipped"}}
            self.assertIn(f"{job}: selected but skipped", test_publishing.required(broken, outputs, event="pull_request"))

    def test_conn_docs_plans_check_flow_data_without_regenerating_it(self):
        for task_check in (False, True):
            with self.subTest(task_check=task_check):
                steps, _ = self.cli_steps("conn/docs/index.mdx", task_check=task_check)
                self.assertEqual([s for s in steps if s.group == "conn-docs"], [
                    check.Step("conn-docs", "flows data current", "conn", ["python3", "docs/flows/build.py", "--check"]),
                    check.Step("conn-docs", "shared renderer copy current", ".",
                               ["node", "tools/sequence-diagram/build.mjs", "--check"]),
                    check.Step("conn-docs", "site adapter test", ".",
                               ["node", "--test", "tools/sequence-diagram/test/conn-site.test.mjs"]),
                ])

    def test_conn_flow_check_detects_shard_drift_without_writing(self):
        steps, _ = self.cli_steps("conn/docs/index.mdx")
        flow = next(s for s in steps if s.group == "conn-docs" and s.label == "flows data current")
        with tempfile.TemporaryDirectory() as directory:
            docs = Path(directory) / "conn/docs"
            (docs / "flows").mkdir(parents=True)
            shutil.copyfile(ROOT / "conn/docs/flows/build.py", docs / "flows/build.py")
            (docs / "index.mdx").write_text('<div className="flow-at" data-chart="example"></div>')
            (docs / "flows/example.mmd").write_text("flowchart LR\nA --> B\n")
            shard = docs / "flows-data/example.js"

            def snapshot():
                return {p: (p.stat().st_mtime_ns, p.read_bytes()) for p in docs.rglob("*") if p.is_file()}

            for case in ("current", "missing", "stale", "extra"):
                with self.subTest(case=case):
                    subprocess.run(["python3", "docs/flows/build.py"], cwd=docs.parent, check=True, capture_output=True)
                    if case == "missing":
                        shard.unlink()
                    elif case == "stale":
                        shard.write_text("stale")
                    elif case == "extra":
                        shard.with_name("extra.js").write_text("extra")
                    before = snapshot()
                    result = subprocess.run(flow.argv, cwd=Path(directory) / flow.cwd, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0 if case == "current" else 1, result.stderr)
                    self.assertEqual(snapshot(), before)

    def test_tool_suites_follow_their_own_inputs_and_keep_validators(self):
        for product, tool, suite, validators in (
            ("crates/hub/src/app.rs", "contracts/hub-inventory/test_callers.py",
             "unit tests", {"callers", "inventory (no catalogue)", "gate test names"}),
            ("docs/flows/task/show.mmd", "docs/flows/check.py", "flows unit tests", {"flows check"}),
            ("docs/index.mdx", "tools/sequence-diagram/test/renderer.test.mjs", "flow renderer test", {"flows check"}),
            ("crates/core-yaml/core.yaml", "tools/provider-proofs/managed-cli/check.py", "managed-cli unit tests", {"clippy"}),
            ("crates/core-yaml/core.yaml", "tools/provider-proofs/ai-router-release/check.sh", "ai-router-release unit tests", {"clippy"}),
            ("conn/apps/ios/Conn/App.swift", "conn/apps/ios/scripts/check_project.py", "iOS script tests", {"project references"}),
        ):
            with self.subTest(suite=suite):
                steps, _ = self.cli_steps(product)
                self.assertIn(suite, {s.label for s in steps if s.deferred})
                self.assertTrue(validators <= {s.label for s in steps if not s.deferred})
                self.assert_owners([product], steps, set())
                for paths in ([tool], [product, tool]):
                    local, _ = self.cli_steps(*paths)
                    self.assertIn(suite, {s.label for s in local if not s.deferred})
                plain, _ = self.cli_steps(product, task_check=False)
                self.assertIn(suite, {s.label for s in plain if not s.deferred})

    def test_openapi_only_defers_heavy_tests_and_keeps_fast_lint_and_validators(self):
        doc = "docs/openapi.json"
        steps, _ = self.cli_steps(doc)
        self.assert_owners([doc], steps, {"rust", "nats", "docs", "tooling"})
        local = {(s.group, s.label) for s in steps if not s.deferred and not s.needs}
        deferred = {(s.group, s.label) for s in steps if s.deferred}
        self.assertTrue({("orbit", "clippy"), ("api-contract", self.HUB_API),
                         ("api-contract", "operations against docs/openapi.json"),
                         *check.LINUX_CONTRACTS_SHAPE_STEPS} <= local, local)
        self.assertNotIn(("orbit", "fmt"), local)
        self.assertIn(("orbit", "test"), deferred)

    def test_generated_client_runs_its_contract_and_keeps_independent_consumers(self):
        api = "conn/apps/server/crates/conn-hub-api"
        generated = [f"{api}/{p}" for p in ("src/types.rs", "src/ops.rs", "tests/pin.rs", "operations.txt")]
        for paths in (*([p] for p in generated), [*generated, "docs/openapi.json"]):
            with self.subTest(paths=paths):
                steps, _ = self.cli_steps(*paths)
                local = [s for s in steps if not s.deferred and not s.needs]
                self.assertFalse({"conn-core", "conn-server", "conn-ios"} & {s.group for s in local})
                self.assertTrue(any(s.argv[-1] == "api-drift" for s in local))
                # It checks the generated client and runs the crate's tests.
                self.assertIn(self.HUB_API, {s.label for s in local})
                self.assert_owners(paths, steps, {"conn-gpui", "conn-ios", "conn-server-checks", "conn-server-ci"})
        for extra in (f"{api}/src/held_session.rs", f"{api}/Cargo.toml", "conn/crates/conn-ffi/src/lib.rs",
                      "conn/apps/server/crates/conn-server/src/lib.rs", "contracts/hub-shared-operations/src/lib.rs"):
            with self.subTest(extra=extra):
                mixed, _ = self.cli_steps(generated[0], extra)
                self.assertIn("tools/check.sh --group fast-lint", {s.label for s in mixed if not s.deferred})

    def test_direct_server_runs_fast_lint_and_defers_full_rust_and_swift_vs_ffi(self):
        server = "conn/apps/server/crates/conn-server/src/lib.rs"
        steps, _ = self.cli_steps(server)
        fast, = [s for s in steps if s.group == "conn-server" and not s.deferred]
        self.assertEqual(fast.argv, ["tools/check.sh", "--group", "fast-lint"])
        self.assertIn("CONN_SERVER_PACKAGES", fast.env)
        self.assertTrue({"tools/check.sh --group rust", "tools/check.sh --group flows"}
                        <= {s.label for s in steps if s.deferred})
        self.assert_owners([server], steps, {"conn-server-checks", "conn-server-ci"})
        for path, bindings in (("conn/apps/ios/Conn/ConnPhoneApp.swift", False), ("conn/crates/conn-ffi/src/lib.rs", True)):
            steps, _ = self.cli_steps(path)
            self.assertEqual("UniFFI bindings current" in {s.label for s in steps if not s.deferred}, bindings)
            self.assert_owners([path], steps, {"conn-ios"})
            with patch.object(check, "IS_LINUX", False), patch.object(check, "IS_MAC", True):
                mac, _ = self.cli_steps(path)
                self.assertIn("ConnCore.xcframework", {s.label for s in mac if not s.deferred})

    def test_non_orbit_selection_skips_root_metadata(self):
        with patch.object(check, "_root_workspace", side_effect=AssertionError):
            for path in ("conn/apps/ios/Conn/App.swift", "conn/crates/conn-ffi/src/lib.rs", "monorepo/test_check.py"):
                self.assertEqual(check.selection([path])[0], check.ci_plan.Plan([], [], [], False, False))

    def test_nul_delimited_paths_preserve_whitespace_and_rename_endpoints(self):
        import argparse
        with tempfile.TemporaryDirectory() as folder, patch.object(check, "ROOT", Path(folder)):
            def git(*args):
                check.git("-c", "user.name=test", "-c", "user.email=t@example.invalid", *args)
            git("init", "-q")
            old, new, other = "a b", "new\nfile", "tab\tpath\r"
            (Path(folder) / old).touch()
            git("add", ".")
            git("commit", "-qm", "base")
            git("mv", old, new)
            (Path(folder) / other).touch()
            args = argparse.Namespace(paths=None, worktree=True, since=None, diff=None)
            self.assertEqual(check.changed_paths(args), sorted([old, new, other]))
            git("commit", "-qm", "rename")
            args.diff = "HEAD~1..HEAD"
            self.assertEqual(check.changed_paths(args), sorted([old, new]))

    def test_since_keeps_a_file_whose_edit_the_working_tree_reverts(self):
        import argparse
        with tempfile.TemporaryDirectory() as folder, patch.object(check, "ROOT", Path(folder)):
            def git(*args):
                return check.git("-c", "user.name=test", "-c", "user.email=t@example.invalid", *args).strip()
            committed, staged = Path(folder) / "committed", Path(folder) / "staged"
            git("init", "-q")
            for path in (committed, staged):
                path.write_text("base")
            git("add", ".")
            git("commit", "-qm", "base")
            base = git("rev-parse", "HEAD")
            committed.write_text("edited")
            git("commit", "-qam", "edit")
            staged.write_text("edited")
            git("add", ".")
            for path in (committed, staged):
                path.write_text("base")
            self.assertEqual(git("diff", "--name-only", base), "")
            args = argparse.Namespace(paths=None, worktree=False, since=base, diff=None)
            self.assertEqual(check.changed_paths(args), ["committed", "staged"])

    def test_only_direct_orbit_crates_run_clippy_and_unit_tests(self):
        projects = "crates/hub-projects/src/github/actions/mod.rs"
        proto = "crates/proto/src/lib.rs"
        for paths, direct, action_codes in (
            ([projects], ["orbit-hub-projects"], False),
            (["crates/agent/src/lib.rs"], ["orbit-agent"], True),
            ([proto], ["orbit-proto"], True),
            (["crates/ext-tasks/src/lib.rs"], ["orbit-ext-tasks"], False),
            ([proto, projects], ["orbit-hub-projects", "orbit-proto"], True),
        ):
            with self.subTest(paths=paths):
                steps, info = self.cli_steps(*paths)
                full, original = check.plan(paths)
                packages = original["orbit_packages"]
                self.assertIn("orbit-hub", packages)
                if direct == ["orbit-agent"]:
                    # orbit-ext-metrics and orbit-ext-tasks test what the agent makes of theirs, so their tests depend on it.
                    self.assertEqual(packages, ["orbit-agent", "orbit-ext-metrics", "orbit-ext-tasks", "orbit-hub"])
                self.assertEqual(info["orbit_packages"], packages)
                self.assertEqual(info["orbit_clippy_packages"], direct)
                orbit_local = [s for s in steps if s.group == "orbit" and not s.deferred and not s.needs]
                expected_labels = ["fmt", "clippy", check.DIRECT_TEST_LABEL] + ([check.ACTION_CODES_LABEL] if action_codes else [])
                self.assertEqual([s.label for s in orbit_local], expected_labels)
                self.assertEqual(orbit_local[2].argv, ["dev/cargo.sh", "test", "--locked",
                                                       *(a for n in direct for a in ("-p", n)), "--lib", "--bins"])
                self.assertEqual(orbit_local[1].argv, ["dev/cargo.sh", "clippy", "--locked",
                                                       *(a for n in direct for a in ("-p", n)), "--tests", "--", "-D", "warnings"])
                orbit_deferred = {s.label for s in steps if s.group == "orbit" and s.deferred}
                self.assertTrue({"test", "live NATS tests", "reverse-dependent clippy"} <= orbit_deferred, orbit_deferred)
                omitted = [n for n in packages if n not in direct]
                rev, = [s for s in steps if s.group == "orbit" and s.label == "reverse-dependent clippy"]
                self.assertEqual(rev, check.Step(
                    "orbit", "reverse-dependent clippy", ".",
                    ["dev/cargo.sh", "clippy", "--locked", *(a for n in omitted for a in ("-p", n)),
                     "--tests", "--", "-D", "warnings"], {"CARGO_INCREMENTAL": "0"}, deferred=check.DEFERRED_REASON))
                self.assert_owners(paths, steps, {"rust", "rust-clippy", "nats"})

    def test_conn_orbit_runs_its_realtime_tests_with_a_real_bus(self):
        """No CI job runs the ignored live_bus_* tests, so the task check never defers them, also when the change is
        cross-cutting and every other Rust test is."""
        orbit = "conn/crates/conn-orbit/src/realtime.rs"
        for paths in ([orbit], [orbit, "conn/Cargo.toml", "conn/Cargo.lock"], [orbit, "monorepo/check.py"]):
            with self.subTest(paths=paths):
                steps, _ = self.cli_steps(*paths)
                (bus,) = [s for s in steps if s.label == check.LIVE_BUS_LABEL]
                self.assertEqual((bus.argv, bus.deferred, bus.needs),
                                 (["conn/crates/conn-orbit/tests/live-bus.sh"], "", ""))
                self.assertTrue(os.access(ROOT / bus.cwd / bus.argv[0], os.X_OK))
        steps, _ = self.cli_steps("conn/crates/conn-theme/src/lib.rs")
        self.assertNotIn(check.LIVE_BUS_LABEL, [s.label for s in steps])
        with patch.object(check, "IS_LINUX", False):
            (bus,) = [s for s in check.plan([orbit])[0] if s.label == check.LIVE_BUS_LABEL]
            self.assertEqual((bool(bus.needs), bus.kind), (True, "platform"))

    def direct_tests(self, *paths):
        """The local unit test steps' arguments after `test --locked`, and the workspace test steps' reasons."""
        steps, _ = self.cli_steps(*paths)
        local = {s.group: (s.cwd, s.argv[s.argv.index("--locked") + 1:]) for s in steps
                 if s.label == check.DIRECT_TEST_LABEL and not s.deferred}
        reasons = {s.group: s.deferred for s in steps
                   if s.group in check.DIRECT_TEST_WORKSPACES and s.label == "test"}
        for s in steps:
            if s.label in ("doctests", "live NATS tests"):
                self.assertTrue(s.deferred or s.needs, s)
        return local, reasons

    def test_a_few_direct_crates_run_their_unit_tests_in_their_own_workspace(self):
        redact, git, dns = "crates/redact/src/lib.rs", "crates/git/src/lib.rs", "crates/dns/src/main.rs"
        hub, theme, github = "crates/hub/src/app.rs", "conn/crates/conn-theme/src/lib.rs", "contracts/github-pr/src/lib.rs"
        for paths, expected in (
            ([redact], {"orbit": (".", ["-p", "orbit-redact", "--lib", "--bins"])}),
            ([redact, git, dns], {"orbit": (".", ["-p", "orbit-dns", "-p", "orbit-git", "-p", "orbit-redact",
                                                  "--lib", "--bins"])}),
            # Cargo refuses --lib for binary-only crates; orbit-hub's suite stays in hosted CI.
            ([dns], {"orbit": (".", ["-p", "orbit-dns", "--bins"])}),
            ([hub, redact], {"orbit": (".", ["-p", "orbit-redact", "--lib", "--bins"])}),
            ([hub], {}),
            ([theme], {"conn-core": ("conn", ["-p", "conn-theme", "--lib", "--bins"])}),
            # An Orbit member too: tested once.
            ([github], {"contracts": ("contracts", ["-p", "orbit-github-pr", "--lib", "--bins"])}),
        ):
            with self.subTest(paths=paths), patch.dict(os.environ, {"ORBIT_TEST_NATS_SERVER": "/bin/true"}):
                local, reasons = self.direct_tests(*paths)
                self.assertEqual(local, expected)
                self.assertTrue(set(expected) <= set(reasons))
                self.assertEqual(set(reasons.values()), {check.DEFERRED_REASON})

    def test_wide_changes_defer_every_unit_test_with_the_reason(self):
        crates = [f"crates/{name}/src/lib.rs" for name in (
            "ext-ai-router", "ext-analytics", "ext-conn", "ext-documents", "ext-metrics", "ext-tasks",
            "ext-upcloud", "ext-vault", "extension", "github-api", "github-repository", "orbit-bus",
        )]
        theme = "conn/crates/conn-theme/src/lib.rs"
        self.assertEqual(self.direct_tests(*crates)[0]["orbit"][1].count("-p"), check.DIRECT_TEST_LIMIT)
        wide = "the change is cross-cutting"
        for paths, reason in (
            ([*crates, theme], f"13 directly changed crates, over the limit of {check.DIRECT_TEST_LIMIT}"),
            (["clippy.toml", crates[0]], wide), (["rust-toolchain.toml", crates[0]], wide),
            (["conn/rust-toolchain.toml", theme], wide), (["conn/.cargo/config.toml", theme], wide),
            (["contracts/rustfmt.toml", crates[0]], wide),
            ([".github/workflows/conn-checks.yml", crates[0]], wide),
            (["tools/ci-plan/plan.py", crates[0]], None), (["tools/ci-plan/test_plan.py", crates[0]], wide),
        ):
            with self.subTest(paths=paths):
                local, reasons = self.direct_tests(*paths)
                self.assertEqual(local, {})
                self.assertTrue(reasons)
                for deferred in reasons.values():
                    self.assertTrue(deferred.startswith(check.DEFERRED_REASON), deferred)
                    if reason:
                        self.assertEqual(deferred, f"{check.DEFERRED_REASON}: {reason}")

    def test_manifests_and_lockfiles_keep_direct_tests_running(self):
        ext = "crates/ext-tasks/src/lib.rs"
        theme = "conn/crates/conn-theme/src/lib.rs"
        for paths, expected in (
            (["Cargo.toml", ext], {"orbit": (".", ["-p", "orbit-ext-tasks", "--lib", "--bins"])}),
            (["Cargo.lock", ext], {"orbit": (".", ["-p", "orbit-ext-tasks", "--lib", "--bins"])}),
            (["conn/Cargo.toml", theme], {"conn-core": ("conn", ["-p", "conn-theme", "--lib", "--bins"])}),
            (["conn/Cargo.lock", theme], {"conn-core": ("conn", ["-p", "conn-theme", "--lib", "--bins"])}),
            (["contracts/Cargo.toml", ext], {"orbit": (".", ["-p", "orbit-ext-tasks", "--lib", "--bins"])}),
            (["contracts/Cargo.lock", ext], {"orbit": (".", ["-p", "orbit-ext-tasks", "--lib", "--bins"])}),
            (["Cargo.lock"], {}),
            (["conn/Cargo.lock"], {}),
        ):
            with self.subTest(paths=paths):
                local, reasons = self.direct_tests(*paths)
                self.assertEqual(local, expected)
                for group, deferred in reasons.items():
                    if group == "contracts" and any(check.exporter_shape_input(p) for p in paths):
                        self.assertEqual(deferred, "")
                    else:
                        self.assertEqual(deferred, check.DEFERRED_REASON)

    def bus_proof(self, *paths, **kwargs):
        """The suites of the agent bus proof that run, with their arguments, and the reasons of the `test` steps."""
        with patch.dict(check.os.environ, {"ORBIT_TEST_NATS_SERVER": "/tools/nats-server"}):
            steps, _ = self.cli_steps(*paths, **kwargs)
        label = check.AGENT_BUS_PROOF_LABEL
        self.assertFalse([s for s in steps if s.label.startswith(label) and (s.deferred or s.needs)])
        return ({s.label.removeprefix(label).strip(): s.argv for s in steps if s.label.startswith(label)},
                {s.group: s.deferred for s in steps if s.group in check.DIRECT_TEST_WORKSPACES and s.label == "test"})

    def test_a_changed_agent_bus_module_runs_every_suite_also_in_a_wide_change(self):
        def suite(package, target, first, *more):
            return ["dev/cargo.sh", "test", "--locked", "-p", package, *target, first, "--", *more]
        limit, library, binary = "--test-threads=4", ["--lib"], ["--bin", "orbit-agent"]
        expected = {name: suite("orbit-agent", library, f"{name}::tests::", limit)
                    for name in ("bus", "bus_orders", "hub_calls", "journal", "orders", "lane")}
        # `orders::tests::` alone would also match the tests of bus_orders.
        expected["orders"] += ["--skip", "bus_orders::tests::"]
        expected |= {
            "calls beside NATS": suite("orbit-agent", library, "hub_calls::tests::live_nats_", limit, "--ignored"),
            "transport": suite("orbit-agent", library, "transport::tests::", limit),
            "leaving NATS": suite("orbit-agent", library, "transport::tests::live_nats_", limit, "--ignored"),
            "agent ways": suite("orbit-agent", binary, "ways::tests::live_nats_",
                                "process_states::tests::live_nats_", limit, "--ignored"),
            "agent start": suite("orbit-agent", binary, "ways::tests::the_bus_hears_", "ways::tests::an_agent_under_",
                                 limit),
            "agent and Hub": suite("orbit-hub", ["--bin", "orbit-hub"],
                                   "core_tests::core_agent_transport::live_nats_", limit, "--ignored"),
            "uplink": suite("orbit-ai-forwarder", library, "uplink::tests::", limit),
            "agent calls and logs": suite("orbit-agent", binary, "executor::calls::", "executor::logs::",
                                          "executor::database::", "executor::bus::",
                                          "executor::hub_switch::bus_tests::", limit),
            "agent settings": suite("orbit-agent", binary, "egress_policy::", "observer::websocket_apps::",
                                    "ai_forwarder::", "github_credentials::", "wake::", limit,
                                    *(part for name in check.AGENT_BUS_PROOF_SUITES["agent settings"].skip
                                      for part in ("--skip", name))),
            "agent reports": suite("orbit-agent", binary, "observer::state::", "schedule_reports::",
                                   "process_states::", limit),
            "agent firewall": suite("orbit-agent", binary, "executor::firewall::confirm::", limit),
            "hub state": suite("orbit-hub-core", library, "presence::tests::a_node_",
                               "bus_link::tests::a_node_is_certified_", limit)}
        wide = f"{check.DEFERRED_REASON}: the change is cross-cutting"
        bus = "crates/agent/src/bus.rs"
        for paths, reason in (([bus], check.DEFERRED_REASON), (["Cargo.lock", bus], check.DEFERRED_REASON),
                              (["clippy.toml", bus], wide),
                              (["Cargo.lock", "crates/agent/Cargo.toml", "contracts/bus-client/src/client.rs",
                                "monorepo/check.py", bus], None)):
            with self.subTest(paths=paths):
                suites, reasons = self.bus_proof(*paths)
                self.assertEqual(suites, expected)
                self.assertEqual(list(suites), list(expected))
                # Beside the rule for every other test, which stays as it was.
                self.assertTrue(reasons["orbit"].startswith(check.DEFERRED_REASON))
                if reason:
                    self.assertEqual(reasons["orbit"], reason)
        for path in check.AGENT_BUS_PROOF_INPUTS:
            self.assertTrue((check.ROOT / path).is_file(), path)
            self.assertEqual(self.bus_proof(path)[0], expected)

    def test_other_changes_and_profiles_run_no_agent_bus_proof(self):
        for paths in (["crates/agent/src/lib.rs"], ["crates/agent/src/executor/bus.rs"], ["crates/orbit-bus/src/lib.rs"],
                      ["contracts/bus-client/src/client.rs"], ["Cargo.lock", "crates/redact/src/lib.rs"],
                      ["monorepo/check.py"], ["docs/flows/node/bus-certificate.mmd"]):
            with self.subTest(paths=paths):
                self.assertEqual(self.bus_proof(*paths)[0], {})
        bus = "crates/agent/src/bus.rs"
        self.assertEqual(self.bus_proof(bus, task_check=False)[0], {})
        with patch.object(check, "IS_LINUX", False), patch.object(check, "IS_MAC", True):
            self.assertEqual(self.bus_proof(bus)[0], {})

    def test_the_agent_bus_proof_finds_a_nats_server_or_says_that_it_needs_one(self):
        suite = check.AGENT_BUS_PROOF_SUITES["calls beside NATS"]
        for given, found, server in (("/given", "/found", "/given"), (None, "/found", "/found"), (None, None, None)):
            env = {k: v for k, v in os.environ.items() if k != "ORBIT_TEST_NATS_SERVER"}
            env |= {"ORBIT_TEST_NATS_SERVER": given} if given else {}
            with self.subTest(given=given, found=found), patch.dict(check.os.environ, env, clear=True), \
                    patch.object(check.shutil, "which", return_value=found):
                step = check.agent_bus_step("calls beside NATS", suite)
                self.assertEqual(step.env.get("ORBIT_TEST_NATS_SERVER"), server)
                # Without one a strict run fails: it is a missing tool, and no step that does not apply here.
                self.assertEqual((bool(step.needs), step.kind), (server is None, "tool"))

    def test_the_agent_bus_proof_names_tests_that_exist(self):
        crates = {"orbit-agent": "agent", "orbit-ai-forwarder": "ai-forwarder", "orbit-hub": "hub",
                  "orbit-hub-core": "hub-core"}
        for name, suite in check.AGENT_BUS_PROOF_SUITES.items():
            src = check.ROOT / "crates" / crates[suite.package] / "src"
            for module in (m.removesuffix("::tests::") for m in suite.modules if m.endswith("::tests::")):
                self.assertIn("mod tests", (src / f"{module}.rs").read_text())
            for test in suite.required:
                with self.subTest(suite=name, test=test):
                    self.assertTrue(test.startswith(suite.modules))
                    *folders, module, tests, function = test.split("::")
                    base = src.joinpath(*folders)
                    files = [base / f"{module}.rs", base / f"{module}_tests.rs", base / module / "mod.rs",
                             base / module / f"{tests}.rs"]
                    found = [path for path in files if path.is_file() and f"fn {function}(" in path.read_text()]
                    self.assertEqual(len(found), 1, files)

    HUB = "crates/hub/src"

    def hub_filters(self, *paths):
        """The module filters of the targeted orbit-hub step, or None without one."""
        steps, _ = self.cli_steps(*paths)
        found = [s for s in steps if s.label == check.HUB_TARGETED_TEST_LABEL]
        if not found:
            return None
        step, = found
        command = ["dev/cargo.sh", "test", "--locked", "-p", "orbit-hub", "--bin", "orbit-hub", "--", "--test-threads=4"]
        self.assertEqual((step.group, step.cwd, step.argv[:len(command)], step.deferred), ("orbit", ".", command, ""))
        suite, = [s for s in steps if (s.group, s.label) == ("orbit", "test")]
        self.assertEqual((step.env, suite.deferred), (suite.env, check.DEFERRED_REASON))
        self.assertLess(steps.index(step), steps.index(suite))
        return step.argv[len(command):]

    def integration_tests(self, *paths):
        """The local integration test steps as {(group, crate): (folder, targets)}."""
        steps, _ = self.cli_steps(*paths)
        found = {}
        for s in steps:
            if not s.label.startswith(check.DIRECT_INTEGRATION_TEST_LABEL):
                continue
            head, tail = s.argv[:s.argv.index("--test")], s.argv[s.argv.index("--test"):]
            name = head[-1]
            cargo = "dev/cargo.sh" if s.group == "orbit" else "cargo"
            self.assertEqual(head, [cargo, "test", "--locked", "-p", name])
            self.assertEqual(s.label, f"{check.DIRECT_INTEGRATION_TEST_LABEL} ({name})")
            self.assertEqual((tail[-2:], set(tail[:-2:2]), s.deferred), (["--", "--test-threads=4"], {"--test"}, ""))
            suite, = [t for t in steps if (t.group, t.label) == (s.group, "test")]
            self.assertTrue(suite.deferred)
            self.assertEqual(s.env, suite.env)
            self.assertLess(steps.index(s), steps.index(suite))
            self.assertNotIn((s.group, name), found)
            found[s.group, name] = (s.cwd, tail[1:-2:2])
        return found

    PACKAGE = '[package]\nname = "c"\n'

    @contextlib.contextmanager
    def rust_tree(self, files):
        with tempfile.TemporaryDirectory() as folder, patch.object(check, "ROOT", Path(folder)):
            for name, text in files.items():
                (Path(folder) / name).parent.mkdir(parents=True, exist_ok=True)
                (Path(folder) / name).write_text(text)
            yield

    def test_changed_hub_modules_run_their_own_unit_tests(self):
        for paths, expected in (
            (["api/resource_tests/route_publication.rs"], ["api::resource_tests::route_publication::"]),
            # Nested #[path] modules whose names differ from their files.
            (["api/extensions_tests/tasks_merge/eviction.rs"],
             ["api::extensions::tests::tasks_merge::merge_queue::eviction::"]),
            # A test file inside a changed module adds no second filter.
            (["operations/relocate/dns.rs", "operations/relocate/dns_tests.rs"], ["operations::relocate::dns::"]),
            # A module with too many tests is left out, not the proof beside it.
            (["api/extensions.rs", "api/extensions_tests/tasks_insights.rs"],
             ["api::extensions::tests::tasks_insights::"]),
            (["api/mod.rs"], None), (["main.rs"], None),
            # A helper without tests, and live NATS tests that are all ignored.
            (["api/extensions_tests/tasks_merge/actions.rs"], None), (["core_tests/core_nats_config.rs"], None),
            (["api/deleted_tests.rs"], None),
        ):
            with self.subTest(paths=paths):
                self.assertEqual(self.hub_filters(*(f"{self.HUB}/{p}" for p in paths)), expected)
        vault = "crates/hub/tests/support/vault.rs"
        self.assertEqual(self.hub_filters(vault), ["vault_tests::"])
        self.assertEqual(self.integration_tests(vault), {})

    def test_targeted_hub_tests_keep_the_gate_of_direct_tests(self):
        proof = f"{self.HUB}/api/resource_tests/route_publication.rs"
        others = [f"crates/{name}/src/lib.rs" for name in (
            "ext-ai-router", "ext-analytics", "ext-conn", "ext-documents", "ext-metrics", "ext-tasks",
            "ext-upcloud", "ext-vault", "extension", "github-api", "github-repository", "orbit-bus",
        )]
        for extra in (["clippy.toml"], ["tools/ci-plan/plan.py"], others):
            with self.subTest(extra=extra):
                self.assertIsNone(self.hub_filters(proof, *extra))
                self.assertEqual(self.integration_tests("crates/hub/tests/cli.rs", *extra), {})
        self.assertEqual(self.hub_filters(proof, "Cargo.lock"), ["api::resource_tests::route_publication::"])
        local, _ = self.direct_tests(proof, others[0])
        self.assertEqual(local, {"orbit": (".", ["-p", "orbit-ext-ai-router", "--lib", "--bins"])})

    def test_real_multi_module_hub_diff_fits_raised_budget(self):
        filters = self.hub_filters(f"{self.HUB}/api/tests.rs", f"{self.HUB}/api/resource_tests/operation_list.rs")
        self.assertEqual(filters, ["api::resource_tests::operation_list::", "api::tests::"])

    def test_the_hub_budget_counts_what_the_filters_run(self):
        def tests(count):
            return "#[test]\nfn t() {}\n" * count
        limit = check.HUB_TARGETED_TEST_LIMIT
        with self.rust_tree({
            "crates/hub/Cargo.toml": self.PACKAGE,
            check.HUB_ROOT: "mod full; mod half; mod rest; mod one; mod wide; mod near; mod over_near;",
            f"{self.HUB}/full.rs": tests(limit), f"{self.HUB}/half.rs": "mod inner;" + tests(limit // 2),
            f"{self.HUB}/half/inner.rs": tests(1), f"{self.HUB}/rest.rs": tests(limit - limit // 2 - 1),
            f"{self.HUB}/one.rs": tests(1), f"{self.HUB}/wide.rs": tests(limit + 1),
            f"{self.HUB}/near.rs": tests(1), f"{self.HUB}/over_near.rs": tests(limit),
        }):
            for names, expected in (
                (["full"], ["full::"]),
                # Over budget: keep the smaller fitting module instead of dropping every module.
                (["full", "one"], ["one::"]),
                (["wide"], []), (["wide", "one"], ["one::"]),
                # Exactly at the limit: the tests of half::inner count once.
                (["half", "half/inner", "rest"], ["half::", "rest::"]),
                (["half", "rest", "one"], ["one::", "rest::"]),
                # libtest also runs over_near's tests for the filter `near::`.
                (["near"], []),
            ):
                with self.subTest(names=names):
                    filters = check.hub_test_filters([f"{self.HUB}/{name}.rs" for name in names])
                    self.assertEqual([f"{m}::" for m in filters], expected)

    def test_the_rust_module_walk_reads_only_what_linux_builds_and_runs(self):
        with self.rust_tree({
            "c/src/main.rs": '''
                // mod line; #[test]
                /* mod block; /* nested */ #[test] */
                const A: &str = "mod quoted; #[test] {"; const B: &str = r#"mod raw; " #[test] {"#; const C: char = '"';
                pub(crate) mod plain;
                #[cfg(target_os = "macos")] mod mac;
                #[cfg(target_os = "windows")] mod windows;
                #[cfg(not(target_os = "linux"))] mod other;
                #[cfg(not(test))] mod untested;
                #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                #[path = "../shared/support.rs"] pub mod renamed;
                mod missing;
                #[path = "main.rs"] mod cycle;
                #[cfg(test)] mod tests { mod deep; #[test] fn a() {} }
                #[cfg(windows)] mod gone { mod deep; #[test] fn a() {} }
            ''',
            "c/src/plain/mod.rs": "mod child;", "c/src/plain/child.rs": "mod leaf;",
            "c/src/plain/child/leaf.rs": '''
                #[test] fn a() {}
                #[tokio::test(flavor = "multi_thread")] async fn b() {}
                #[laravel::test(app = app)] /// Documented.
                #[cfg(target_os = "linux")] async fn c() {}
                #[test] #[ignore = "live"] fn d() {}
                #[ignore] #[test] fn e() {}
                #[cfg(target_os = "macos")] #[test] fn f() {}
                #[cfg(test)] fn g() {}
                #[test_helper] fn h() {}
            ''',
            # A #[path] file looks for its modules beside itself.
            "c/shared/support.rs": "mod beside;", "c/shared/beside.rs": "#[test] fn a() {}",
            "c/src/tests/deep.rs": "#[test] fn a() {}",
            **{f"c/src/{name}.rs": "#[test] fn a() {}" for name in
               ("line", "block", "quoted", "raw", "mac", "windows", "other", "untested")},
        }):
            files, tests = check.rust_tests("c/src/main.rs", set())
        self.assertEqual(files, {
            "c/src/main.rs": [""], "c/src/plain/mod.rs": ["plain"], "c/src/plain/child.rs": ["plain::child"],
            "c/src/plain/child/leaf.rs": ["plain::child::leaf"], "c/shared/support.rs": ["renamed"],
            "c/shared/beside.rs": ["renamed::beside"], "c/src/tests/deep.rs": ["tests::deep"],
        })
        self.assertEqual(tests, {"plain::child::leaf": 3, "renamed::beside": 1, "tests": 1, "tests::deep": 1})

    def test_changed_integration_test_targets_run(self):
        for paths, expected in (
            (["crates/hub/tests/extension_boundary.rs"], {("orbit", "orbit-hub"): (".", ["extension_boundary"])}),
            (["crates/hub/tests/cli.rs", "crates/hub/tests/extension_boundary.rs", "crates/agent/tests/conn_relay.rs"],
             {("orbit", "orbit-hub"): (".", ["cli", "extension_boundary"]),
              ("orbit", "orbit-agent"): (".", ["conn_relay"])}),
            # A folder is a target only with a main.rs.
            (["crates/orbit-bus/tests/bus/fleet.rs"], {("orbit", "orbit-bus"): (".", ["bus"])}),
            (["crates/proto/tests/support/mod.rs"], {}),
            # A module of a target, in a folder without a main.rs.
            (["conn/crates/conn-orbit/tests/restored_remote/reauthorization.rs"],
             {("conn-core", "conn-orbit"): ("conn", ["restored_remote"])}),
            # Built only with `runner`, a default feature of the crate.
            (["conn/crates/conn-database/tests/helper_stdio.rs"],
             {("conn-core", "conn-database"): ("conn", ["helper_stdio"])}),
            (["conn/crates/conn-state/tests/reducers.rs"], {("conn-core", "conn-state"): ("conn", ["reducers"])}),
            # Non-exporter contracts crate integration target runs through add_direct_tests.
            (["contracts/target-notices/tests/legacy_exchange.rs"],
             {("contracts", "orbit-target-notices"): ("contracts", ["legacy_exchange"])}),
            # Exporter-input contracts tests run through the active `contracts` workspace `test` step.
            (["contracts/hub-shared-operations/tests/session_contract.rs"], {}),
            (["crates/agent/tests/deleted.rs"], {}), (["crates/orbit-bus/src/lib.rs"], {}),
        ):
            with self.subTest(paths=paths):
                self.assertEqual(self.integration_tests(*paths), expected)

    def test_integration_targets_need_a_runnable_test_and_a_main_file(self):
        with self.rust_tree({
            "c/Cargo.toml": self.PACKAGE,
            "c/tests/plain.rs": "#[test] fn a() {}", "c/tests/ignored.rs": "#[test] #[ignore] fn a() {}",
            "c/tests/mac.rs": '//! Doc.\n#![cfg(target_os = "macos")]\n#[test] fn a() {}',
            "c/tests/feature.rs": '#![cfg(feature = "runner")]\n#[test] fn a() {}',
            "c/tests/suite/main.rs": "mod part;", "c/tests/suite/part.rs": "#[test] fn a() {}",
            "c/tests/empty/main.rs": "mod part;", "c/tests/empty/part.rs": "",
            # The helper folder of a target never replaces the target.
            "c/tests/plain/helper.rs": "", "c/tests/support/mod.rs": "#[test] fn a() {}", "c/tests/data.json": "{}", "cc/tests/other.rs": "#[test] fn a() {}",
        }):
            paths = [str(p.relative_to(check.ROOT)) for p in check.ROOT.rglob("*") if p.is_file()]
            for order in (sorted(paths), sorted(paths, reverse=True)):
                self.assertEqual(check.integration_targets([*order, "c/tests/deleted.rs"], "c"), ["plain", "suite"])

    def test_integration_targets_are_the_ones_cargo_builds(self):
        test = "#[test] fn a() {}"
        declared = '''
            [features]
            default = ["on"]
            on = []
            off = []
            [[test]]
            name = "renamed"
            path = "tests/original.rs"
            [[test]]
            name = "elsewhere"
            path = "checks/run.rs"
            [[test]]
            name = "plain"
            [[test]]
            name = "folder"
            [[test]]
            name = "own_main"
            harness = false
            [[test]]
            name = "enabled"
            required-features = ["on"]
            [[test]]
            name = "disabled"
            required-features = ["off"]
        '''
        files = {
            "c/tests/original.rs": "mod shared; " + test, "c/checks/run.rs": "mod beside; " + test,
            "c/checks/beside.rs": "", "c/tests/plain.rs": test, "c/tests/folder/main.rs": test,
            "c/tests/own_main.rs": test, "c/tests/enabled.rs": test, "c/tests/disabled.rs": test,
            "c/tests/found.rs": 'mod shared; #[path = "found/part.rs"] mod part;', "c/tests/found/part.rs": test,
            "c/tests/shared.rs": "", "c/tests/suite/main.rs": test,
        }
        for autotests, discovered in (("", ["found", "suite"]), ("autotests = true\n", ["found", "suite"]),
                                      ("autotests = false\n", [])):
            with self.subTest(autotests=autotests), self.rust_tree(
                    {**files, "c/Cargo.toml": self.PACKAGE + autotests + declared}):
                for paths, expected in (
                    (files, sorted(["elsewhere", "enabled", "folder", "plain", "renamed", *discovered])),
                    (["c/tests/original.rs"], ["renamed"]), (["c/checks/beside.rs"], ["elsewhere"]),
                    (["c/tests/found/part.rs"], [t for t in discovered if t == "found"]),
                    # Every target that holds the changed module.
                    (["c/tests/shared.rs"], sorted(["renamed", *(t for t in discovered if t == "found")])),
                    (["c/tests/own_main.rs", "c/tests/disabled.rs"], []),
                ):
                    self.assertEqual(check.integration_targets(list(paths), "c"), expected)

    def test_default_features_decide_what_is_built(self):
        manifest = {"features": {
            "default": ["a", "dep:x", "x/y", "x?/z"], "a": ["b", "implicit"], "b": ["a"], "off": ["other"], "other": []}}
        self.assertEqual(check.default_features(manifest), {"default", "a", "b", "implicit"})
        self.assertEqual(check.default_features({}), set())
        self.assertEqual(check.default_features({"features": {"off": []}}), set())
        table = '[features]\ndefault = ["on"]\non = ["deep"]\ndeep = []\noff = []\n'
        gated = "".join(f'#[cfg(feature = "{name}")] mod {name}; ' for name in ("deep", "off"))
        with self.rust_tree({
            "c/Cargo.toml": self.PACKAGE + table, "crates/hub/Cargo.toml": self.PACKAGE + table,
            check.HUB_ROOT: gated, **{f"{self.HUB}/{name}.rs": "#[test] fn a() {}" for name in ("deep", "off")},
            **{f"c/tests/{name}.rs": f'#![cfg(feature = "{name}")]\n#[test] fn a() {{}}' for name in ("deep", "off")},
            "c/tests/without.rs": '#[cfg(not(feature = "deep"))] #[test] fn a() {}',
        }):
            self.assertEqual(check.integration_targets(
                [f"c/tests/{name}.rs" for name in ("deep", "off", "without")], "c"), ["deep"])
            self.assertEqual(check.hub_test_filters([f"{self.HUB}/{name}.rs" for name in ("deep", "off")]), ["deep"])

    def test_a_macro_that_writes_tests_has_no_known_count(self):
        test = "#[test] fn a() {}"
        for body, unbounded in (
            ("{ ($($n:ident)*) => { $(#[test] fn $n() { if true {} })* }; }", True),
            ("( ($n:ident) => [ #[tokio::test(start_paused = true)] async fn $n() {} ] );", True),
            ("[ ($n:ident) => { #[laravel::test(app = app)] async fn $n() {} } ];", True),
            ("{ ($n:ident) => { #[test] #[ignore] fn $n() {} }; }", False),
            ('{ ($n:ident) => { #[cfg(target_os = "macos")] #[test] fn $n() {} }; }', False),
            ("{ () => {{ let quoted = \"#[test] fn a() {}\"; quoted }}; }", False),
        ):
            with self.subTest(body=body), self.rust_tree({
                "crates/hub/Cargo.toml": self.PACKAGE, "c/Cargo.toml": self.PACKAGE,
                check.HUB_ROOT: "mod outer; mod beside;", f"{self.HUB}/beside.rs": test,
                f"{self.HUB}/outer.rs": f"mod writer; mod plain; {test}",
                f"{self.HUB}/outer/writer.rs": f"macro_rules! cases {body} mod caller; {test}",
                f"{self.HUB}/outer/writer/caller.rs": "cases! { a } " + test, f"{self.HUB}/outer/plain.rs": test,
                "c/tests/written.rs": f"macro_rules! cases {body} cases!(a);",
            }):
                def filters(*names):
                    return check.hub_test_filters([f"{self.HUB}/{name}.rs" for name in names])
                self.assertEqual(filters("outer", "beside"), ["beside"] if unbounded else ["beside", "outer"])
                self.assertEqual(filters("outer/writer"), [] if unbounded else ["outer::writer"])
                self.assertEqual(filters("outer/writer/caller"), [] if unbounded else ["outer::writer::caller"])
                self.assertEqual(filters("outer/plain"), ["outer::plain"])
                self.assertEqual(check.integration_targets(["c/tests/written.rs"], "c"), ["written"] if unbounded else [])
        # The one macro of orbit-hub writes no test.
        _, tests = check.rust_tests(check.HUB_ROOT, set())
        self.assertNotIn(check.math.inf, tests.values())

    def test_only_a_macro_that_writes_tests_and_escapes_its_module_defers_the_whole_crate(self):
        test = "#[test] fn a() {}"
        cases = "macro_rules! cases { ($n:ident) => { #[test] fn $n() {} }; }"
        mac = '#![cfg(target_os = "macos")]'
        everything, others = ["caller", "plain", "writer"], ["caller", "plain"]
        for writer, expected in (
            (cases, others),
            (f"{cases} use cases as local; pub(crate) use other::thing;", others),
            (f"#[macro_export] {cases}", []),
            (f"{cases} pub(crate) use cases;", []),
            (f"{cases} pub(super) use {{other, cases as renamed}};", []),
            (f"{cases} mod inner {{ pub use super::*; }}", []),
            (f"#[macro_use] mod inner {{ {cases} }} pub(crate) use cases;", []),
            (f'{cases} #[cfg(target_os = "macos")] pub(crate) use cases;', others),
            # Nothing a disabled module defines, calls or re-exports counts.
            (f"mod mac {{ {mac} {cases} pub(crate) use cases; cases!(b); }}", everything),
            # An ordinary macro of the same name, with or without a disabled one that writes tests.
            ("macro_rules! cases { ($n:ident) => { fn $n() {} }; } pub(crate) use cases;", everything),
            (f"mod mac {{ {mac} {cases} }} macro_rules! cases {{ () => {{}}; }} cases!();", everything),
        ):
            with self.subTest(writer=writer), self.rust_tree({
                "crates/hub/Cargo.toml": self.PACKAGE, check.HUB_ROOT: "mod caller; mod plain; mod writer;",
                f"{self.HUB}/writer.rs": f"{writer} {test}", f"{self.HUB}/plain.rs": test,
                f"{self.HUB}/caller.rs": f"use crate::cases as generate; generate!(b); {test}",
            }):
                self.assertEqual(check.hub_test_filters([f"{self.HUB}/{name}.rs" for name in everything]), expected)
        # The crate root's macros are visible everywhere. #[macro_use] hands a module's macros to its parent.
        # A module that shadows a private macro of another one keeps its count.
        shadow = "macro_rules! cases { () => {}; } cases!(); " + test
        for root, expected in ((f"{cases} mod writer; mod plain;", []), ("#[macro_use] mod writer; mod plain;", []),
                               ("mod writer; mod plain;", ["plain"])):
            with self.subTest(root=root), self.rust_tree({
                "crates/hub/Cargo.toml": self.PACKAGE, check.HUB_ROOT: root,
                f"{self.HUB}/writer.rs": cases, f"{self.HUB}/plain.rs": shadow,
            }):
                self.assertEqual(check.hub_test_filters([f"{self.HUB}/plain.rs"]), expected)

    def test_inner_cfgs_decide_for_their_file_or_inline_module(self):
        mac = '#![cfg(target_os = "macos")]'
        with self.rust_tree({
            "c/Cargo.toml": self.PACKAGE, "c/tests/top.rs": f"//! Doc.\n#![allow(unused)]\n{mac}\n#[test] fn a() {{}}",
            "c/tests/inline.rs": f"mod mac {{ {mac} mod part; #[test] fn a() {{}} mod deep {{ #[test] fn b() {{}} }} }}",
            "c/tests/inline/mac/part.rs": "#[test] fn a() {}", "c/tests/mac/part.rs": "#[test] fn a() {}",
            "c/tests/both.rs": f'''
                mod mac {{ #![allow(unused)] {mac} #[test] fn a() {{}} }}
                mod linux {{ #![cfg(target_os = "linux")] #[test] fn a() {{}} }}
                #[test] fn a() {{}}
            ''',
        }):
            self.assertEqual(check.integration_targets(
                [p.relative_to(check.ROOT).as_posix() for p in check.ROOT.rglob("*.rs")], "c"), ["both"])
            self.assertEqual(check.rust_tests("c/tests/both.rs", set())[1], {"linux": 1, "": 1})
            self.assertEqual(check.rust_tests("c/tests/inline.rs", set()), ({"c/tests/inline.rs": [""]}, {}))
            self.assertEqual(check.rust_tests("c/tests/top.rs", set()), ({}, {}))

    def test_too_many_changed_integration_targets_stay_in_hosted_ci(self):
        agent = [f"crates/agent/tests/{name}.rs" for name in
                 ("action_codes", "cli", "conn_guest", "conn_relay", "provisioning_shell")]
        paths = [*agent, "crates/hub/tests/cli.rs", "crates/hub/tests/extension_boundary.rs",
                 "crates/proto/tests/dependencies.rs"]
        found = self.integration_tests(*paths)
        self.assertEqual(sum(len(targets) for _, targets in found.values()), check.DIRECT_INTEGRATION_TEST_LIMIT)
        # The limit is shared by all workspaces, and leaves the unit tests alone.
        paths.append("contracts/target-notices/tests/legacy_exchange.rs")
        self.assertEqual(self.integration_tests(*paths), {})
        self.assertEqual(set(self.direct_tests(*paths)[0]), {"orbit", "contracts"})

    def test_fast_contract_constants_match_real_sources(self):
        # ACTION_CODES_CRATES matches CRATES in crates/agent/tests/action_codes.rs exactly.
        text = (ROOT / "crates/agent/tests/action_codes.rs").read_text()
        match = re.search(r"const CRATES:\s*&\[&str\]\s*=\s*&\[(.*?)\];", text, re.S)
        self.assertIsNotNone(match)
        parsed = tuple(re.findall(r'"([^"]+)"', match.group(1)))
        self.assertEqual(check.ACTION_CODES_CRATES, parsed)

        # GitHub App event invariant filters match real runnable tests in orbit-hub-projects.
        proj_features = check.default_features(check.ci_plan.read_toml(ROOT / "crates/hub-projects/Cargo.toml"))
        _, proj_tests = check.rust_tests("crates/hub-projects/src/lib.rs", proj_features)
        for prefix in check.GITHUB_APP_EVENTS_FILTERS:
            matched = sum(n for name, n in proj_tests.items() if prefix in f"{name}::")
            self.assertGreater(matched, 0, prefix)

        # Hub route inventory filter matches the real test in orbit-hub.
        hub_features = check.default_features(check.ci_plan.read_toml(ROOT / check.HUB_FOLDER / "Cargo.toml"))
        _, hub_tests = check.rust_tests(check.HUB_ROOT, hub_features)
        self.assertGreater(hub_tests["api::tests::route_inventory_tests"], 0)
        self.assertIn("fn registered_routes_export_with_admission_and_idempotency(",
                      (ROOT / "crates/hub/src/api/tests/route_inventory_tests.rs").read_text())

    def test_agent_action_codes_runs_for_scanned_sources_and_skips_unrelated_and_duplicates(self):
        expected_argv = ["dev/cargo.sh", "test", "--locked", "-p", "orbit-agent", "--test", "action_codes"]
        for paths in (
            ["crates/redact/src/lib.rs"],
            ["crates/agent/src/lib.rs"],
            ["contracts/bus-proto/src/order.rs"],
            ["crates/proto/src/action_codes.txt"],
            ["crates/proto/src/action_codes.rs"],
            ["clippy.toml", "crates/redact/src/lib.rs"],
        ):
            with self.subTest(positive=paths):
                steps, _ = self.cli_steps(*paths)
                step, = [s for s in steps if s.label == check.ACTION_CODES_LABEL]
                self.assertEqual((step.group, step.cwd, step.argv, step.deferred, step.needs),
                                 ("orbit", ".", expected_argv, "", ""))
                suite, = [s for s in steps if (s.group, s.label) == ("orbit", "test")]
                self.assertLess(steps.index(step), steps.index(suite))
        # Deduplicated when changed integration tests already run `orbit-agent --test action_codes`.
        steps, _ = self.cli_steps("crates/agent/tests/action_codes.rs")
        self.assertFalse(any(s.label == check.ACTION_CODES_LABEL for s in steps))
        self.assertEqual(self.integration_tests("crates/agent/tests/action_codes.rs"),
                         {("orbit", "orbit-agent"): (".", ["action_codes"])})
        # When >8 integration targets drop direct integration tests, the fast action_codes check still runs.
        many = [*(f"crates/agent/tests/{n}.rs" for n in ("action_codes", "cli", "conn_guest", "conn_relay", "provisioning_shell")),
                "crates/hub/tests/cli.rs", "crates/hub/tests/extension_boundary.rs",
                "crates/proto/tests/dependencies.rs", "contracts/target-notices/tests/legacy_exchange.rs"]
        many_steps, _ = self.cli_steps(*many)
        self.assertTrue(any(s.label == check.ACTION_CODES_LABEL and not s.deferred for s in many_steps))
        # Negative controls: unrelated crates, test-named files, plain check, macOS.
        for paths in (
            ["crates/ext-tasks/src/lib.rs"],
            ["crates/hub-projects/src/github/actions/mod.rs"],
            ["crates/orbit-bus/src/lib.rs"],
            ["crates/agent/src/bus_tests.rs"],
            ["crates/agent/tests/cli.rs"],
            ["contracts/github-pr/src/lib.rs"],
        ):
            with self.subTest(negative=paths):
                steps, _ = self.cli_steps(*paths)
                self.assertFalse(any(s.label == check.ACTION_CODES_LABEL for s in steps))
        plain, _ = self.cli_steps("crates/redact/src/lib.rs", task_check=False)
        self.assertFalse(any(s.label == check.ACTION_CODES_LABEL for s in plain))
        with patch.object(check, "IS_LINUX", False), patch.object(check, "IS_MAC", True):
            mac, _ = self.cli_steps("crates/redact/src/lib.rs")
            self.assertFalse(any(s.label == check.ACTION_CODES_LABEL for s in mac))

    def test_github_app_event_invariants_run_for_db_github_and_deduplicate_with_hub_projects(self):
        db_github = "crates/hub-core/src/db/github.rs"
        expected_argv = ["dev/cargo.sh", "test", "--locked", "-p", "orbit-hub-projects", "--lib", "--",
                         "--test-threads=4", *check.GITHUB_APP_EVENTS_FILTERS]
        for paths in ([db_github], ["Cargo.lock", db_github], ["clippy.toml", db_github]):
            with self.subTest(paths=paths):
                steps, _ = self.cli_steps(*paths)
                step, = [s for s in steps if s.label == check.GITHUB_APP_EVENTS_LABEL]
                self.assertEqual((step.group, step.cwd, step.argv, step.deferred, step.needs),
                                 ("orbit", ".", expected_argv, "", ""))
                suite, = [s for s in steps if (s.group, s.label) == ("orbit", "test")]
                self.assertLess(steps.index(step), steps.index(suite))
        # Deduplicated when orbit-hub-projects's own unit tests already run locally.
        both, _ = self.cli_steps(db_github, "crates/hub-projects/src/github/actions/mod.rs")
        self.assertFalse(any(s.label == check.GITHUB_APP_EVENTS_LABEL for s in both))
        # Negative controls.
        for path in ("crates/hub-core/src/lib.rs", "crates/hub-projects/src/github/actions/mod.rs"):
            steps, _ = self.cli_steps(path)
            self.assertFalse(any(s.label == check.GITHUB_APP_EVENTS_LABEL for s in steps))

    def test_hub_route_inventory_runs_for_non_test_api_sources_and_deduplicates(self):
        expected_argv = ["dev/cargo.sh", "test", "--locked", "-p", "orbit-hub", "--bin", "orbit-hub", "--",
                         "--test-threads=4", check.HUB_ROUTE_INVENTORY_FILTER]
        for paths in (
            ["crates/hub/src/api/mod.rs"],
            ["crates/hub/src/api/idempotency.rs"],
            ["crates/hub/src/api/insights/routes.rs"],
            ["clippy.toml", "crates/hub/src/api/mod.rs"],
        ):
            with self.subTest(positive=paths):
                steps, _ = self.cli_steps(*paths)
                step, = [s for s in steps if s.label == check.HUB_ROUTE_INVENTORY_LABEL]
                self.assertEqual((step.group, step.cwd, step.argv, step.deferred, step.needs),
                                 ("orbit", ".", expected_argv, "", ""))
                suite, = [s for s in steps if (s.group, s.label) == ("orbit", "test")]
                self.assertLess(steps.index(step), steps.index(suite))
        # Deduplicated when contracts/check-hub-api.sh runs or targeted Hub tests already cover api::tests::.
        for paths in (
            ["crates/hub/src/api/mod.rs", "docs/openapi.json"],
            ["crates/hub/src/api/mod.rs", "crates/hub/src/api/tests.rs"],
            ["crates/hub/src/api/tests/route_inventory_tests.rs"],
        ):
            with self.subTest(dedup=paths):
                steps, _ = self.cli_steps(*paths)
                self.assertFalse(any(s.label == check.HUB_ROUTE_INVENTORY_LABEL for s in steps))
        # Negative controls: test files under api/ and non-api Hub files.
        for path in (
            "crates/hub/src/app.rs",
            "crates/hub/src/api/resource_tests/operation_list.rs",
            "crates/hub/src/api/metrics_node_tests.rs",
            "crates/hub/src/api/extensions_tests/tasks_insights.rs",
        ):
            with self.subTest(negative=path):
                steps, _ = self.cli_steps(path)
                self.assertFalse(any(s.label == check.HUB_ROUTE_INVENTORY_LABEL for s in steps))

    def test_exporter_shape_inputs_keep_contracts_tests_and_shape_proofs_without_duplication(self):
        for path in (
            "docs/openapi.json",
            "contracts/hub-shared-operations/src/wire.rs",
            "contracts/hub-shared-operations/tests/session_contract.rs",
            "contracts/hub-operations/src/task.rs",
            "contracts/hub-openapi/src/lib.rs",
            "contracts/Cargo.toml",
            "contracts/Cargo.lock",
        ):
            with self.subTest(positive=path):
                steps, _ = self.cli_steps(path)
                local = {(s.group, s.label) for s in steps if not s.deferred and not s.needs}
                self.assertTrue(check.LINUX_CONTRACTS_SHAPE_STEPS <= local, (path, local))
                # No redundant direct/integration test steps for contracts or shared contract crates in orbit.
                self.assertFalse(any(s.group == "contracts" and s.label == check.DIRECT_TEST_LABEL for s in steps))
                self.assertFalse(any(s.group == "contracts"
                                     and s.label.startswith(check.DIRECT_INTEGRATION_TEST_LABEL) for s in steps))
                orbit_direct = [s for s in steps if s.group == "orbit" and s.label == check.DIRECT_TEST_LABEL]
                self.assertEqual(orbit_direct, [])
        # Negative controls: non-exporter contract crates, inert provenance docs, root Cargo.lock, and macOS.
        for path in (
            "contracts/github-pr/src/lib.rs",
            "contracts/bus-proto/src/lib.rs",
            "Cargo.lock",
        ):
            with self.subTest(negative=path):
                steps, _ = self.cli_steps(path)
                deferred = {(s.group, s.label) for s in steps if s.deferred}
                self.assertTrue(check.LINUX_CONTRACTS_SHAPE_STEPS <= deferred, (path, deferred))
        self.assertFalse(check.exporter_shape_input("contracts/hub-shared-operations/PROVENANCE.md"))
        with patch.object(check, "IS_LINUX", False), patch.object(check, "IS_MAC", True):
            for path in ("docs/openapi.json", "contracts/hub-openapi/src/lib.rs"):
                steps, _ = self.cli_steps(path)
                deferred = {(s.group, s.label) for s in steps if s.deferred}
                self.assertTrue(check.LINUX_CONTRACTS_SHAPE_STEPS <= deferred, (path, deferred))

    def test_orbit_direct_clippy_includes_non_member_inputs_and_excludes_inert_sources(self):
        proto = "crates/proto/src/lib.rs"
        for path, extra in (
            ("node/setup.sh", ["orbit-agent"]),
            ("node/README.md", []),
            ("docs/openapi.json", ["orbit-hub"]),
            ("dev/fanout/orbit-runtime-refresh", ["orbit-agent", "orbit-slice6-proof"]),
            ("contracts/hub-shared-operations/PROVENANCE.md", []),
            ("crates/core-yaml/src/bin/nightly/main.rs", []),
        ):
            with self.subTest(path=path):
                _, info = self.cli_steps(proto, path)
                self.assertEqual(info["orbit_clippy_packages"], sorted(["orbit-proto", *extra]))

    def test_uniffi_bindings_deferred_for_indirect_rust_and_kept_for_ffi_or_ios(self):
        indirect = "conn/crates/conn-state/src/lib.rs"
        steps, _ = self.cli_steps(indirect)
        bindings, = [s for s in steps if (s.group, s.label) == ("conn-ios", "UniFFI bindings current")]
        self.assertEqual(bindings.deferred, check.DEFERRED_REASON)
        self.assert_owners([indirect], steps, {"conn-ios"})
        plain, _ = self.cli_steps(indirect, task_check=False)
        plain_bindings, = [s for s in plain if (s.group, s.label) == ("conn-ios", "UniFFI bindings current")]
        self.assertEqual(plain_bindings.deferred, "")
        for direct in ("conn/crates/conn-ffi/src/lib.rs", "conn/apps/ios/scripts/ios-bindings.sh"):
            with self.subTest(direct=direct):
                direct_steps, _ = self.cli_steps(direct)
                direct_bindings, = [s for s in direct_steps
                                    if (s.group, s.label) == ("conn-ios", "UniFFI bindings current")]
                self.assertEqual(direct_bindings.deferred, "")

    def test_leaf_and_workspace_wide_orbit_clippy_keeps_the_original_packages(self):
        proto = "crates/proto/src/lib.rs"
        for paths, fmt_argv in (
            (["crates/hub/src/app.rs"], ["cargo", "fmt", "-p", "orbit-hub", "--", "--check"]),
            (["clippy.toml", proto], ["cargo", "fmt", "-p", "orbit-proto", "--", "--check"]),
            (["rust-toolchain.toml", proto], ["cargo", "fmt", "-p", "orbit-proto", "--", "--check"]),
            (["unknown-root/file", proto], ["cargo", "fmt", "--all", "--", "--check"]),
        ):
            with self.subTest(paths=paths):
                steps, info = self.cli_steps(*paths)
                steps = [s for s in steps if s.label not in (check.HUB_TARGETED_TEST_LABEL, check.ACTION_CODES_LABEL)]
                full, original = check.plan(paths)
                expected = [s for s in check.task_check_profile(full) if s.group == "orbit"]
                expected[0].argv = fmt_argv
                if len(paths) > 1:
                    test, = [s for s in expected if s.label == "test"]
                    test.deferred += ": the change is cross-cutting"
                self.assertEqual([s for s in steps if s.group == "orbit"], expected)
                self.assertEqual(info["orbit_packages"], original["orbit_packages"])
                self.assertNotIn("orbit_clippy_packages", info)

    def test_root_manifest_and_lockfile_narrow_or_defer_orbit_clippy(self):
        for path, keeps_full_fmt in (("Cargo.lock", False), ("Cargo.toml", True)):
            with self.subTest(only=path):
                steps, info = self.cli_steps(path)
                self.assertEqual(info["orbit_clippy_packages"], [])
                clippy, = [s for s in steps if (s.group, s.label) == ("orbit", "clippy")]
                self.assertEqual(clippy.deferred, check.DEFERRED_REASON)
                self.assertFalse(any(s.label == "reverse-dependent clippy" for s in steps))
                fmts = [s for s in steps if (s.group, s.label) == ("orbit", "fmt")]
                if keeps_full_fmt:
                    self.assertEqual([s.argv for s in fmts], [["cargo", "fmt", "--all", "--", "--check"]])
                else:
                    self.assertEqual(fmts, [])
                self.assertTrue(any(not s.deferred and not s.needs and s.group != check.ALWAYS for s in steps))
                self.assert_owners([path], steps, {"rust", "rust-clippy", "nats"})
        proto = "crates/proto/src/lib.rs"
        for paths, direct in (
            (["Cargo.lock", proto], ["orbit-proto"]),
            (["Cargo.toml", proto], ["orbit-proto"]),
            (["Cargo.toml", "docs/openapi.json"], ["orbit-hub"]),
            (["Cargo.toml", "node/setup.sh"], ["orbit-agent"]),
            (["Cargo.toml", "dev/fanout/orbit-runtime-refresh"], ["orbit-agent", "orbit-proto", "orbit-slice6-proof"]),
        ):
            with self.subTest(paths=paths):
                steps, info = self.cli_steps(*paths)
                self.assertEqual(info["orbit_clippy_packages"], direct)
                clippy, = [s for s in steps if (s.group, s.label) == ("orbit", "clippy")]
                self.assertEqual(clippy.deferred, "")
                self.assertEqual(clippy.argv, ["dev/cargo.sh", "clippy", "--locked",
                                               *(a for n in direct for a in ("-p", n)), "--tests", "--", "-D", "warnings"])
                self.assertTrue(any(s.label == "reverse-dependent clippy" and s.deferred == check.DEFERRED_REASON
                                    for s in steps))
                self.assert_owners(paths, steps, {"rust", "rust-clippy", "nats"})

    def test_task_check_fmt_scopes_by_cargo_package_and_falls_back_safely(self):
        # Single crate and mixed edition-2021 + edition-2024 crates run one cargo fmt -p step.
        steps_2024, _ = self.cli_steps("crates/redact/src/lib.rs")
        fmt_2024, = [s for s in steps_2024 if s.group == "orbit" and s.label == "fmt"]
        self.assertEqual(fmt_2024.argv, ["cargo", "fmt", "-p", "orbit-redact", "--", "--check"])
        self.assertTrue(check.static_step(fmt_2024))

        mixed, _ = self.cli_steps("crates/git/src/lib.rs", "crates/redact/src/lib.rs")
        mixed_fmt, = [s for s in mixed if s.group == "orbit" and s.label == "fmt"]
        self.assertEqual(mixed_fmt.argv, ["cargo", "fmt", "-p", "orbit-git", "-p", "orbit-redact", "--", "--check"])

        # Macro-loaded migration .rs files map cleanly to their Cargo package (accepted by cargo fmt -p).
        ext_mig = "crates/ext-tasks/database/migrations/2026_12_27_950000_create_task_ci_retries.rs"
        mig_steps, _ = self.cli_steps(ext_mig)
        mig_fmt, = [s for s in mig_steps if s.group == "orbit" and s.label == "fmt"]
        self.assertEqual(mig_fmt.argv, ["cargo", "fmt", "-p", "orbit-ext-tasks", "--", "--check"])

        srv_mig = ("conn/apps/server/crates/conn-app-db/database/migrations/"
                   "2026_12_02_000007_harden_annotations_and_webhook_replay_keys.rs")
        srv_mig_steps, _ = self.cli_steps(srv_mig)
        srv_mig_fast, = [s for s in srv_mig_steps
                         if (s.group, s.label) == ("conn-server", "tools/check.sh --group fast-lint")]
        self.assertEqual(srv_mig_fast.env.get("CONN_SERVER_FMT_PACKAGES"), "conn-app-db")

        # Crates with include!() or #[rustfmt::skip] still map cleanly to their owning package.
        self.assertEqual(
            check.workspace_fmt_packages("conn/apps/server", [
                "conn/apps/server/crates/conn-contract/src/lib.rs",
                "conn/apps/server/crates/conn-provider-acp/src/instructions.rs",
            ]),
            ["conn-contract", "conn-provider-acp"],
        )

        # Cross-workspace edits scope each workspace independently without forcing root fallback.
        cross_steps, _ = self.cli_steps("crates/redact/src/lib.rs", "contracts/bus-proto/src/lib.rs")
        cross_orbit_fmt, = [s for s in cross_steps if (s.group, s.label) == ("orbit", "fmt")]
        cross_contracts_fmt, = [s for s in cross_steps if (s.group, s.label) == ("contracts", "fmt")]
        self.assertEqual(cross_orbit_fmt.argv, ["cargo", "fmt", "-p", "orbit-redact", "--", "--check"])
        self.assertEqual(cross_contracts_fmt.argv, ["cargo", "fmt", "-p", "orbit-bus-proto", "--", "--check"])

        # Standalone workspace (remote-control): scopes to its package and omits when only crates/proto changed.
        rc_steps, _ = self.cli_steps("apps/remote-control/src/main.rs")
        rc_fmt, = [s for s in rc_steps if s.group == "remote-control" and s.label == "fmt"]
        self.assertEqual(rc_fmt.argv, ["cargo", "fmt", "-p", "remote-control", "--", "--check"])
        proto_steps, _ = self.cli_steps("crates/proto/src/lib.rs")
        self.assertFalse(any(s.group == "remote-control" and s.label == "fmt" for s in proto_steps))

        # Editing root Cargo.toml or conn/rustfmt.toml falls back to full cargo fmt.
        root_toml_steps, _ = self.cli_steps("Cargo.toml", "crates/redact/src/lib.rs")
        root_toml_fmt, = [s for s in root_toml_steps if (s.group, s.label) == ("orbit", "fmt")]
        self.assertEqual(root_toml_fmt.argv, ["cargo", "fmt", "--all", "--", "--check"])

        cfg_steps, _ = self.cli_steps("conn/rustfmt.toml", "conn/crates/conn-theme/src/lib.rs",
                                      "conn/apps/server/crates/conn-server/src/lib.rs")
        core_fmt, = [s for s in cfg_steps if (s.group, s.label) == ("conn-core", "fmt")]
        self.assertEqual(core_fmt.argv, ["cargo", "fmt", "--all", "--", "--check"])
        srv_fast, = [s for s in cfg_steps if (s.group, s.label) == ("conn-server", "tools/check.sh --group fast-lint")]
        self.assertNotIn("CONN_SERVER_FMT_PACKAGES", srv_fast.env)

        # Nested/shared rustfmt.toml between workspace root and members, or repo-root rustfmt.toml, falls back to full fmt.
        nested_srv_steps, _ = self.cli_steps("conn/apps/server/crates/rustfmt.toml")
        nested_srv_fast, = [s for s in nested_srv_steps
                            if (s.group, s.label) == ("conn-server", "tools/check.sh --group fast-lint")]
        self.assertNotIn("CONN_SERVER_FMT_PACKAGES", nested_srv_fast.env)
        self.assertIsNone(check.workspace_fmt_packages("conn/apps/server", ["rustfmt.toml"]))
        self.assertIsNone(check.workspace_fmt_packages(".", ["crates/rustfmt.toml"]))
        self.assertIsNone(check.workspace_fmt_packages(".", ["rustfmt.toml"]))
        root_cfg_steps, _ = self.cli_steps("rustfmt.toml", "crates/redact/src/lib.rs")
        root_cfg_fmt, = [s for s in root_cfg_steps if (s.group, s.label) == ("orbit", "fmt")]
        self.assertEqual(root_cfg_fmt.argv, ["cargo", "fmt", "--all", "--", "--check"])

        # Conn server fast-lint passes changed packages, __NONE__ when no server .rs changed, or unset on Cargo.toml/unmapped .rs.
        srv_rs = "conn/apps/server/crates/conn-server/src/lib.rs"
        srv_steps, _ = self.cli_steps(srv_rs)
        fast, = [s for s in srv_steps if (s.group, s.label) == ("conn-server", "tools/check.sh --group fast-lint")]
        rust_def, = [s for s in srv_steps if (s.group, s.label) == ("conn-server", "tools/check.sh --group rust")]
        self.assertEqual(fast.env.get("CONN_SERVER_FMT_PACKAGES"), "conn-server")
        self.assertNotIn("CONN_SERVER_FMT_PACKAGES", rust_def.env)

        srv_toml, _ = self.cli_steps("conn/apps/server/Cargo.toml")
        fast_toml, = [s for s in srv_toml if (s.group, s.label) == ("conn-server", "tools/check.sh --group fast-lint")]
        self.assertNotIn("CONN_SERVER_FMT_PACKAGES", fast_toml.env)

        srv_lock, _ = self.cli_steps("conn/apps/server/Cargo.lock")
        fast_lock, = [s for s in srv_lock if (s.group, s.label) == ("conn-server", "tools/check.sh --group fast-lint")]
        self.assertEqual(fast_lock.env.get("CONN_SERVER_FMT_PACKAGES"), "__NONE__")

        # Existing unmapped .rs files fall back to full cargo fmt; excluded dirs do not.
        self.assertIsNone(
            check.workspace_fmt_packages("conn/apps/server", ["conn/apps/server/fixtures/decode-check/src/lib.rs"])
        )
        with patch.object(check, "checkout_file", return_value=True):
            self.assertIsNone(check.workspace_fmt_packages(".", ["crates/unlisted/src/lib.rs"]))
        self.assertEqual(check.workspace_fmt_packages("conn", ["conn/vendor/quinn/src/lib.rs"]), [])
        self.assertEqual(
            check.workspace_fmt_packages("conn/apps/server", ["conn/apps/server/crates/conn-hub-api/src/lib.rs"]), []
        )

        # Keep fmt when it is the only runnable step on Linux (e.g., macOS-only gpui asset change).
        gpui_asset, _ = self.cli_steps("conn/apps/gpui/assets/icon.png")
        gpui_fmt, = [s for s in gpui_asset if (s.group, s.label) == ("conn-desktop", "fmt")]
        self.assertEqual(gpui_fmt.argv, ["cargo", "fmt", "--all", "--", "--check"])

        # Non-task-check keeps workspace-wide cargo fmt.
        plain, _ = self.cli_steps("crates/redact/src/lib.rs", task_check=False)
        plain_fmt, = [s for s in plain if (s.group, s.label) == ("orbit", "fmt")]
        self.assertEqual(plain_fmt.argv, ["cargo", "fmt", "--all", "--", "--check"])

    def test_plain_and_mac_profiles_keep_reverse_dependent_tests(self):
        agent = "crates/agent/src/lib.rs"
        self.assertEqual(self.cli_steps(agent, task_check=False), check.plan([agent]))
        with patch.object(check, "IS_LINUX", False), patch.object(check, "IS_MAC", True):
            steps, info = self.cli_steps(agent)
            full, _ = check.plan([agent])
            self.assertEqual(steps, check.task_check_profile(full))
            self.assertNotIn("orbit_clippy_packages", info)
            self.assertNotIn(check.DIRECT_TEST_LABEL, {s.label for s in steps})

    def test_trusted_only_keeps_tooling_and_defers_every_full_only_step(self):
        for path in ("tools/ci-plan/surfaces.py", "monorepo/check.py"):
            with self.subTest(path=path):
                steps, info = self.cli_steps(path)
                full, _ = check.plan([path])
                self.assertEqual([s for s in steps if not s.deferred], [s for s in full if s.group == "tooling"])
                self.assertEqual([s.label for s in steps[:3]], ["ci-plan unit tests", "check.py unit tests",
                                                              "actionlint"])
                self.assertEqual([(s.group, s.label) for s in steps if s.deferred == check.DEFERRED_REASON],
                                 [(s.group, s.label) for s in full if s.group != "tooling"])
                self.assertEqual(info["orbit_packages"], [])
                self.assertIn("[orbit] test", info["deferred"])
                self.assertIn("[conn-server] tools/check.sh --group rust", info["deferred"])

    def test_trusted_exceptions_stay_direct(self):
        for path in ("monorepo/README.md", "monorepo/test_check.py", "tools/ci-plan/test_plan.py",
                     ".github/workflows/ci.yml.bak"):
            self.assertFalse(check.full_trusted(path), path)
        steps, _ = self.cli_steps("monorepo/check.py", "monorepo/README.md")
        self.assertEqual({s.group for s in steps if not s.deferred}, {"prose", "tooling"})

    def test_workflow_runs_release_tools_alongside_server_fast_lint(self):
        workflow = ".github/workflows/ci.yml"
        for extra in ([], ["conn/apps/server/tools/release/workflows.test.mjs"]):
            with self.subTest(extra=extra):
                steps, _ = self.cli_steps(workflow, *extra)
                local = [s for s in steps if not s.deferred]
                groups = {"tooling", "conn-server-release-tools", "release-selection"}
                if extra:
                    groups.add("hub-inventory")
                self.assertEqual({s.group for s in local}, groups)
                suite, = [s for s in local if s.group == "conn-server-release-tools"]
                self.assertIn("tools/release/workflows.test.mjs", suite.argv)
        server = "conn/apps/server/crates/conn-server/src/lib.rs"
        steps, _ = self.cli_steps(workflow, server)
        fast, = [s for s in steps if s.group == "conn-server" and not s.deferred]
        self.assertEqual(fast.argv, ["tools/check.sh", "--group", "fast-lint"])
        self.assertTrue(any(s.group == "conn-server-release-tools" and not s.deferred for s in steps))

    def test_the_main_build_and_release_selection_tests_run_in_a_task_check(self):
        """No other local step runs them, and what the publisher and the Hub's release code agree on is their subject."""
        for path in (".github/workflows/ci.yml", "tools/main_deploy_ready.py", "tools/test_main_deploy_ready.py",
                     "tools/ci-plan/github.py", "crates/hub-projects/src/github/release.rs",
                     "crates/hub-projects/src/github/release/plan.rs"):
            with self.subTest(path=path):
                steps, _ = self.cli_steps(path)
                python, *deployment, rust = [s for s in steps if s.group == "release-selection"]
                self.assertEqual(len(deployment), path == "tools/main_deploy_ready.py")
                self.assertEqual((python.deferred, rust.deferred), ("", ""))
                self.assertEqual(python.argv[-5:], ["-s", "tools", "-p", "test_main_deploy_ready.py", "-v"])
                self.assertEqual(rust.argv, [*check.orbit_cargo(), "test", "--locked", "-p", "orbit-hub-projects",
                                             "--lib", "github::release::"])
        fleet = "crates/agent/src/executor/instance/fleet"
        source = (check.ROOT / fleet / "runtime.rs").read_text()
        self.assertIn(f"fn {check.DEPLOYMENT_SELECTION_TEST}()", source)
        for path in (f"{fleet}/runtime.rs", f"{fleet}/published.rs", f"{fleet}/published_selection.json"):
            with self.subTest(path=path):
                self.assertTrue((check.ROOT / path).is_file())
                steps, _ = self.cli_steps(path)
                python, deployment = [s for s in steps if s.group == "release-selection"]
                self.assertEqual((python.deferred, deployment.deferred), ("", ""))
                self.assertEqual(deployment.argv[-1], check.DEPLOYMENT_SELECTION_TEST)
        steps, _ = self.cli_steps("tools/ci-plan/surfaces.py", "crates/agent/src/lib.rs")
        self.assertFalse([s for s in steps if s.group == "release-selection"])

    def test_mixed_selector_and_agent_keep_exact_direct_commands_and_inventory(self):
        agent = "crates/agent/src/lib.rs"
        steps, info = self.cli_steps("tools/ci-plan/plan.py", agent)
        direct, scoped = self.cli_steps(agent)
        self.assertEqual([s for s in steps if not s.deferred and s.group != "tooling"],
                         [s for s in direct if not s.deferred and s.label != check.DIRECT_TEST_LABEL])
        self.assertEqual(info["orbit_packages"], scoped["orbit_packages"])
        self.assertIn("orbit-agent", info["orbit_packages"])
        self.assertEqual(sum(s.group == "hub-inventory" and not s.deferred for s in steps), 3)

    def test_mixed_selector_and_projects_keep_tooling_and_narrow_orbit_clippy(self):
        projects = "crates/hub-projects/src/github/actions/mod.rs"
        steps, info = self.cli_steps("tools/ci-plan/plan.py", projects)
        direct, scoped = self.cli_steps(projects)
        self.assertEqual(info["orbit_packages"], scoped["orbit_packages"])
        self.assertEqual(info["orbit_clippy_packages"], ["orbit-hub-projects"])
        self.assertEqual([s for s in steps if s.group == "orbit" and not s.deferred],
                         [s for s in direct if s.group == "orbit" and not s.deferred
                          and s.label != check.DIRECT_TEST_LABEL])
        self.assertEqual([s for s in steps if s.label.startswith("reverse-dependent")],
                         [s for s in direct if s.label.startswith("reverse-dependent")])
        self.assertTrue(any(s.group == "tooling" and not s.deferred for s in steps))

    def test_inventory_input_is_kept_even_when_the_path_is_trusted(self):
        with patch.object(surfaces, "hub_inventory_input", return_value=True):
            steps, _ = self.cli_steps("tools/ci-plan/surfaces.py")
        self.assertEqual({s.group for s in steps if not s.deferred}, {"tooling", "hub-inventory"})

    def test_unknown_and_large_diffs_keep_the_full_profile(self):
        trusted = "monorepo/check.py"
        for paths in ([trusted, "unknown-root/file"], [trusted, "conn/apps/server/src/main.rs"],
                      [trusted, *(f"tools/ci-plan/{i}.py" for i in range(surfaces.LARGE_DIFF))]):
            with self.subTest(second=paths[1]):
                steps, _ = self.cli_steps(*paths)
                full, _ = check.plan(paths)
                expected = check.task_check_profile(full)
                for step in expected:
                    if step.group in check.DIRECT_TEST_WORKSPACES and step.label == "test":
                        step.deferred += ": the change is cross-cutting"
                self.assertEqual(steps, expected)
                self.assertIn(("orbit", "clippy"), {(s.group, s.label) for s in steps if not s.deferred})
                self.assertIn(("orbit", "test"), {(s.group, s.label) for s in steps if s.deferred})

    def test_remote_control_runs_fmt_and_clippy_locally_and_defers_tests(self):
        local_expected = {("remote-control", "fmt"), ("remote-control", "clippy")}
        for path in ("apps/remote-control/src/main.rs", "apps/remote-control/README.md", "crates/proto/src/lib.rs"):
            with self.subTest(path):
                kept, deferred = self.profiled(path)
                self.assertTrue(local_expected <= kept)
                self.assertIn(("remote-control", "test"), deferred)
        steps, info = check.plan(["apps/remote-control/src/main.rs"], graphs=GRAPHS, workspace=WORKSPACE)
        self.assertEqual(info["jobs"], ["remote-control"])
        self.assertEqual([s.argv for s in steps], [
            ["cargo", "fmt", "--all", "--", "--check"],
            ["cargo", "clippy", "--locked", "--tests", "--", "-D", "warnings"],
            ["cargo", "test", "--locked"],
        ])
        for step in steps:
            self.assertEqual(step.cwd, "apps/remote-control")
            self.assertEqual(step.env["CARGO_INCREMENTAL"], "0")
            self.assertFalse(step.needs)

    def test_an_openapi_diff_runs_the_hub_api_contract_and_lint_and_defers_orbit_tests(self):
        kept, deferred = self.profiled(*self.DOCUMENT_DIFF)
        self.assertIn(("orbit", "test"), deferred)
        self.assertTrue({("api-contract", self.HUB_API), ("api-contract", "operations against docs/openapi.json"),
                         ("orbit", "fmt"), ("orbit", "clippy")} <= kept, kept)
        # A document-only OpenAPI change selects no Conn Server check to defer.
        self.assertFalse(any(g == "conn-server" for g, _ in kept | deferred))

    def test_a_conn_server_diff_runs_fast_lint_and_defers_rust_flows_and_musl(self):
        kept, deferred = self.profiled("conn/apps/server/src/main.rs")
        self.assertTrue({("conn-server", "tools/check.sh --group rust"),
                         ("conn-server", "tools/check.sh --group flows"),
                         ("conn-server", "musl release build")} <= deferred, deferred)
        self.assertIn(("conn-server", "tools/check.sh --group fast-lint"), kept)

    def test_every_hub_api_input_runs_the_contract(self):
        api = "conn/apps/server/crates/conn-hub-api"
        for path in ("contracts/check-hub-api.sh", "docs/openapi.json", "contracts/conn-session.json",
                     "contracts/hub-inventory/callers.json", f"{api}/src/types.rs", f"{api}/src/held_session.rs",
                     "conn/crates/conn-orbit/src/profile.rs", "contracts/hub-shared-operations/src/wire.rs"):
            with self.subTest(path):
                steps, _ = self.cli_steps(path)
                step, = [s for s in steps if s.argv == ["contracts/check-hub-api.sh"]]
                self.assertEqual((step.label, step.deferred, step.needs), (self.HUB_API, "", ""))
                self.assertFalse(check.static_step(step))

    def test_plan_and_run_without_the_flag_are_unchanged(self):
        for paths in (self.DOCUMENT_DIFF, ("conn/apps/server/src/main.rs",)):
            with self.subTest(paths=paths):
                steps, info = check.plan(list(paths), graphs=GRAPHS, workspace=WORKSPACE)
                self.assertFalse(any(s.deferred for s in steps))
                self.assertNotIn("deferred", info)
        out = self.cli("plan", "--paths", *self.DOCUMENT_DIFF)
        self.assertNotIn("deferred", out)
        self.assertIn(f"    [api-contract] {self.HUB_API}", out)
        out = self.cli("plan", "--task-check", "--paths", *self.DOCUMENT_DIFF)
        self.assertIn(f"    [api-contract] {self.HUB_API}", out)
        self.assertIn(f"SKIP ({check.DEFERRED_REASON})  [orbit] test", out)
        self.assertIn('"deferred": [', out)

    def cli(self, *argv):
        import contextlib
        import io
        with contextlib.redirect_stdout(io.StringIO()) as out, patch.object(sys, "argv", ["check.py", *argv]):
            self.assertEqual(check.main(), 0)
        return out.getvalue()

    def fake_steps(self):
        # The deferred programs' folder is `monorepo`, where that script does not exist: run without the flag, they
        # are missing tools (setup failures), never the real 30-minute scripts.
        return [
            check.Step("api-contract", "drift", ".", ["true"]),
            check.Step("conn-server", "rust", ".", ["true"]),
            check.Step("conn-server", "flows", "monorepo", ["tools/check.sh", "--group", "flows"]),
            check.Step("conn-server", "musl", "monorepo", ["cargo", "build-musl-release"], needs="musl-gcc"),
        ]

    def strict_run(self, steps, task_check=True):
        import contextlib
        import io
        import tempfile
        argv = ["check.py", "run", "--strict", "--paths", "x"] + (["--task-check"] if task_check else [])
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stdout(io.StringIO()) as out, \
                patch.object(check, "plan", return_value=(steps, {})), \
                patch.object(sys, "argv", [*argv, "--report", f"{directory}/r.json"]):
            code = check.main()
            document = json.loads(Path(f"{directory}/r.json").read_text())
        return code, out.getvalue(), document

    def test_run_reports_deferred_steps_as_skipped_with_their_reason(self):
        code, out, document = self.strict_run(self.fake_steps())
        self.assertEqual(code, 0, out)
        self.assertEqual({k: document[k] for k in ("status", "exit_code", "failures")},
                         {"status": "passed", "exit_code": 0, "failures": {"check": 0, "setup": 0}})
        self.assertEqual([(r["step"], r["result"], r.get("reason")) for r in document["steps"]], [
            ("plan", "passed", None), ("drift", "passed", None), ("rust", "passed", None),
            ("flows", "skipped", check.DEFERRED_REASON), ("musl", "skipped", check.DEFERRED_REASON)])
        self.assertIn(f"SKIP  [conn-server] flows: {check.DEFERRED_REASON}", out)
        self.assertIn("2 passed, 0 inapplicable (platform or live), 2 deferred to hosted CI, 0 failed", out)
        # Without the flag the same steps are run as before: here, two missing tools.
        code, out, document = self.strict_run(self.fake_steps(), task_check=False)
        self.assertEqual((code, document["failures"]), (2, {"check": 0, "setup": 2}), out)
        self.assertFalse(any(r["result"] == "skipped" for r in document["steps"]))

    def test_a_task_check_run_that_executes_nothing_fails_without_strict(self):
        # The musl build alone is selected, and deferred: --task-check never passes a run that checked nothing.
        import contextlib
        import io
        import tempfile
        argv = ["check.py", "run", "--task-check", "--paths", ".github/workflows/conn-server-ci.yml",
                "--group", "conn-server"]
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stdout(io.StringIO()) as out, \
                patch.object(check, "IS_LINUX", True), patch.object(check, "IS_MAC", False), \
                patch.object(sys, "argv", [*argv, "--report", f"{directory}/r.json"]):
            code = check.main()
            document = json.loads(Path(f"{directory}/r.json").read_text())
        self.assertEqual((code, document["status"], document["exit_code"]), (2, "setup_failure", 2), out.getvalue())
        self.assertEqual([(r["step"], r["result"], r.get("reason")) for r in document["steps"]], [
            ("plan", "passed", None), ("musl release build", "skipped", check.DEFERRED_REASON), ("executed", "failed", None)])
        self.assertEqual(document["steps"][-1]["failure"], "setup")
        self.assertIn("no check step ran", out.getvalue())
        # Without --task-check the interactive run is unchanged: a skip is no failure.
        code, out, results = StrictRun.run_steps(self, [check.Step("t", "lint", ".", ["true"], needs="actionlint")],
                                                 strict=False)
        self.assertEqual((code, results), (0, [("lint", "skipped")]), out)

    def test_platform_steps_stay_inapplicable_on_a_mac(self):
        # On a Mac the Linux-only steps keep their platform reason; only what Linux CI could run is deferred.
        with patch.object(check, "IS_LINUX", False), patch.object(check, "IS_MAC", True):
            steps, _ = check.plan(["conn/apps/server/crates/conn-hub-api/operations.txt"],
                                  graphs=GRAPHS, workspace=WORKSPACE)
            check.task_check_profile(steps)
            wanted = {"operations against docs/openapi.json", self.HUB_API, "musl release build",
                      "tools/check.sh --group flows"}
            steps = [s for s in steps if s.group in ("api-contract", "conn-server") and s.label in wanted]
            self.assertEqual({s.label for s in steps}, wanted)
            code, out, document = MacTaskCheckProfile.task_run(self, steps)
        self.assertEqual(code, 0, out)
        results = {r["step"]: r for r in document["steps"]}
        for label in (self.HUB_API, "musl release build"):
            self.assertEqual((results[label]["result"], results[label]["kind"]), ("inapplicable", "platform"), label)
            self.assertTrue(results[label]["needs"].startswith("linux"), results[label])
        for label in ("operations against docs/openapi.json", "tools/check.sh --group flows"):
            self.assertEqual((results[label]["result"], results[label]["reason"]),
                             ("skipped", check.MAC_DEFERRED_REASON), label)
        self.assertIn("0 passed, 2 inapplicable (platform or live), 2 deferred to hosted CI, 0 failed", out)

    def test_strict_failures_and_the_zero_executed_guard_hold(self):
        failing = check.Step("orbit", "clippy", ".", ["sh", "-c", "exit 3"])
        code, out, document = self.strict_run([failing, *self.fake_steps()[2:3]])
        self.assertEqual((code, document["status"]), (1, "check_failure"), out)
        # Only deferred steps: nothing executed, a setup failure, never a pass.
        code, out, document = self.strict_run([s for s in self.fake_steps() if s.label == "flows"])
        self.assertEqual((code, document["status"]), (2, "setup_failure"), out)
        self.assertEqual([(r["step"], r["result"]) for r in document["steps"]],
                         [("plan", "passed"), ("flows", "skipped"), ("executed", "failed")])
        self.assertIn("no check step ran", out)

    def test_linux_stops_at_first_failure_and_reports_it(self):
        later = check.Step("t", "later", ".", ["true"])
        for failed, code, message in (
            (check.Step("t", "check", ".", ["false"]), 1, "exit 1"),
            (check.Step("t", "timeout", ".", ["sh", "-c", "exit 124"]), 2, "exit 124"),
            (check.Step("t", "needs", ".", ["true"], needs="lint"), 2, "missing lint"),
            (check.Step("t", "missing", ".", ["no-such-tool-for-check-py"]), 2, "missing no-such-tool"),
            (check.Step("t", "start", "no-such-directory", ["true"]), 2, "cannot start true"),
        ):
            with self.subTest(failed=failed.label), patch.object(check, "run_program", wraps=check.run_program) as run:
                status, out, document = self.strict_run([failed, later])
                self.assertNotIn(later, [call.args[0] for call in run.call_args_list])
                self.assertEqual((status, document["exit_code"]), (code, code), out)
                kind = "check" if code == 1 else "setup"
                self.assertEqual(document["status"], f"{kind}_failure")
                self.assertEqual([(s["step"], s["failure"]) for s in document["steps"]],
                                 [("plan", None), (failed.label, kind)])
                self.assertIn(message, out)
                self.assertIn("1 failed (", out)
                self.assertIn(f"\n  [t] {failed.label}", out)

    def test_linux_still_checks_lockfiles_and_plain_strict_still_runs_every_step(self):
        steps = [check.Step("t", "bad", ".", ["false"]), check.Step("t", "later", ".", ["true"])]
        with patch.object(check, "LOCKFILES", ["Cargo.lock"]), patch.object(check, "digest", side_effect=["a", "b"]):
            code, out, document = self.strict_run(steps)
        self.assertEqual((code, document["exit_code"], document["failures"]), (1, 1, {"check": 1, "setup": 1}))
        self.assertEqual([s["step"] for s in document["steps"]], ["plan", "bad", "unchanged"])
        self.assertIn("2 failed (1 check, 1 setup)\n  [t] bad (exit 1)\n  [lockfiles] unchanged", out)
        code, out, document = self.strict_run(steps, task_check=False)
        self.assertEqual(code, 1, out)
        self.assertEqual([s["result"] for s in document["steps"]], ["failed", "passed"])


class MacTaskCheckProfile(unittest.TestCase):
    """--task-check on a Mac: macOS checks, Remote Control and prose run locally. Other Linux steps go to hosted
    Linux CI and reported as skipped with its reason. A run where nothing ran passes only when something was deferred
    and every other step is Linux-only; a macOS step blocked by a missing Swift or Xcode fails it closed."""

    GPUI = ("conn-desktop", "fmt"), ("conn-desktop", "clippy")

    def setUp(self):
        for name, value in (("IS_LINUX", False), ("IS_MAC", True)):
            patcher = patch.object(check, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def profiled(self, *paths):
        steps, _ = check.plan(list(paths), graphs=GRAPHS, workspace=WORKSPACE)
        check.task_check_profile(steps)
        for s in steps:
            if s.deferred:
                desktop_test = (s.group, s.label) == ("conn-desktop", "test")
                self.assertEqual(s.deferred, check.DEFERRED_REASON if desktop_test else check.MAC_DEFERRED_REASON)
        return steps

    def sets(self, steps):
        local = {(s.group, s.label) for s in steps if not s.deferred and not s.needs}
        deferred = {(s.group, s.label) for s in steps if s.deferred}
        inapplicable = {(s.group, s.label) for s in steps if not s.deferred and s.needs}
        return local, deferred, inapplicable

    def task_run(self, steps):
        """A strict --task-check run of `steps` with every local program replaced by `true` (nothing compiles)."""
        import contextlib
        import io
        import tempfile
        steps = [check.Step(s.group, s.label, ".", ["true"], needs=s.needs, kind=s.kind, deferred=s.deferred)
                 for s in steps]
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stdout(io.StringIO()) as out:
            report = Path(directory) / "r.json"
            code = check.run_steps(steps, str(report), strict=True, task_check=True)
            document = json.loads(report.read_text())
        # Report::is_consistent (crates/proto/src/instance_check.rs): the status names the exit code.
        statuses = {"passed": 0, "check_failure": 1, "setup_failure": 2}
        self.assertEqual((statuses[document["status"]], document["exit_code"]), (code, code))
        return code, out.getvalue(), document

    def results(self, document):
        return {(r["group"], r["step"]): r for r in document["steps"]}

    def test_remote_control_runs_locally_for_app_and_proto(self):
        for path in ("apps/remote-control/src/main.rs", "crates/proto/src/lib.rs"):
            with self.subTest(path):
                local, deferred, _ = self.sets(self.profiled(path))
                expected = {("remote-control", label) for label in ("fmt", "clippy", "test")}
                if path.startswith("crates/proto/"):
                    expected.add(("orbit", "macOS agent tests"))
                    self.assertIn(("orbit", "clippy"), deferred)
                self.assertEqual(local, expected)

    def test_screen_helper_requires_swift_on_mac(self):
        steps = self.profiled(surfaces.SCREEN_HELPER + "/Sources/OrbitRemoteControlHelper/Encoder.swift")
        swift, = [s for s in steps if s.argv[0] == "swift"]
        self.assertFalse(swift.needs or swift.deferred)
        with patch.dict(swift.env, PATH=""):
            code, out, report = StrictRun.run_with_report(self, [swift], task_check=True)
        self.assertEqual(code, 2, out)
        self.assertEqual(report["steps"][0]["missing"], "swift")

    def test_screen_helper_streams_and_replays_results_after_later_steps(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            package = surfaces.SCREEN_HELPER
            steps = self.profiled(package + "/Tests/OrbitRemoteControlHelperTests/FrameGuardTests.swift")
            swift, = [s for s in steps if s.group == "remote-control" and s.cwd == "."]
            self.assertFalse(swift.deferred or swift.needs)
            self.assertEqual(swift.argv, ["swift", "test", "--package-path", package])
            stub = root / "swift"
            stub.write_text("""#!/bin/sh
echo "Executed 1 test, with 0 failures"
echo "PSNR-Y=45.2 $3 stats: %s hw=true" >&2
echo "PSNR-Y=44.5"
echo "stats: codec=hevc"
echo "Executed 21 tests, with 0 failures in 16 seconds" >&2
exit "$STATUS"
""" % ("x" * 150))
            stub.chmod(0o755)
            swift.env.update(PATH=folder, STATUS="7")
            later = [check.Step("other", f"later {i}", ".", ["true"], deferred="hosted") for i in range(70)]
            code, out, report = StrictRun.run_with_report(self, [swift, *later], task_check=True)
            self.assertEqual(code, 1, out)
            self.assertEqual(report["steps"][0]["exit_code"], 7)
            self.assertEqual(out.count("PSNR-Y=45.2"), 2)
            tail = out.splitlines()[-64:]
            self.assertTrue(all(len(line) < 160 for line in tail))
            replay = "\n".join(tail).split("later 69")[-1]
            self.assertIn(f"Swift tests {package} (exit", replay)
            self.assertIn(f"PSNR-Y=45.2 {package} stats:", replay)
            for line in ("x" * 150 + " hw=true", "PSNR-Y=44.5", "stats: codec=hevc", "Executed 21 tests"):
                self.assertEqual(replay.count(line), 1)
            self.assertNotIn("Executed 1 test,", replay)

    def test_desktop_only_runs_fmt_and_clippy_and_defers_tests(self):
        steps = self.profiled("conn/apps/gpui/crates/conn-desktop/src/main.rs")
        clippy, = [s for s in steps if (s.group, s.label) == ("conn-desktop", "clippy")]
        self.assertEqual(clippy.argv,
                         ["cargo", "clippy", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"])
        code, out, document = self.task_run(steps)
        self.assertEqual(code, 0, out)
        results = self.results(document)
        self.assertEqual({k for k, r in results.items() if r["result"] == "passed"}, set(self.GPUI))
        test = results["conn-desktop", "test"]
        self.assertEqual((test["result"], test["reason"]), ("skipped", check.DEFERRED_REASON))

    def test_a_desktop_and_hub_diff_runs_only_the_desktop_checks(self):
        steps = self.profiled("conn/apps/gpui/src/main.rs", "crates/hub/src/app.rs")
        local, deferred, inapplicable = self.sets(steps)
        self.assertEqual(local, set(self.GPUI))
        self.assertEqual(inapplicable, set())
        self.assertTrue({("orbit", "fmt"), ("orbit", "clippy"), ("orbit", "test")} <= deferred, deferred)
        self.assertTrue(any(g == "hub-inventory" for g, _ in deferred), deferred)
        code, out, document = self.task_run(steps)
        self.assertEqual((code, document["status"]), (0, "passed"), out)
        results = self.results(document)
        self.assertEqual({k for k, r in results.items() if r["result"] == "passed"}, set(self.GPUI))
        self.assertEqual({k for k, r in results.items() if r["result"] == "skipped"}, deferred)
        self.assertIn(f"SKIP  [orbit] test: {check.MAC_DEFERRED_REASON}", out)

    def test_an_agent_diff_runs_only_the_macos_agent_tests(self):
        with patch.dict(os.environ, {"ORBIT_TEST_NATS_SERVER": ""}):
            steps = self.profiled("crates/agent/src/main.rs")
        local, deferred, inapplicable = self.sets(steps)
        self.assertEqual(local, {("orbit", "macOS agent tests")})
        self.assertTrue({("orbit", "fmt"), ("orbit", "clippy"), ("orbit", "test"), ("orbit", "live NATS tests")}
                        <= deferred, deferred)
        self.assertEqual(inapplicable, set())
        code, out, document = self.task_run(steps)
        self.assertEqual(code, 0, out)
        passed = [k for k, r in self.results(document).items() if r["result"] == "passed"]
        self.assertEqual(passed, [("orbit", "macOS agent tests")])

    def test_a_linux_only_diff_runs_nothing_and_passes_with_every_step_deferred(self):
        steps = self.profiled("crates/hub/src/app.rs", "docs/openapi.json")
        local, deferred, inapplicable = self.sets(steps)
        self.assertEqual(local, set())
        self.assertIn(("api-contract", "operations against docs/openapi.json"), deferred)
        # The Linux-only script stays inapplicable, never deferred: hosted Linux CI runs it as its own job.
        self.assertEqual(inapplicable, {("api-contract", TaskCheckProfile.HUB_API)})
        code, out, document = self.task_run(steps)
        self.assertEqual((code, document["status"], document["failures"]), (0, "passed", {"check": 0, "setup": 0}), out)
        # Honest: no step claims to have passed, and each deferred step carries its reason.
        self.assertFalse(any(r["result"] == "passed" for r in document["steps"]), document["steps"])
        for key in deferred:
            self.assertEqual(self.results(document)[key]["reason"], check.MAC_DEFERRED_REASON, key)
        self.assertIn(f"0 selected steps ran locally: no macOS-only check applies; {len(deferred)} deferred to hosted Linux CI",
                      out)
        self.assertNotIn("no check step ran", out)

    def test_a_swift_or_xcode_diff_without_the_tool_fails_closed(self):
        for path, step in (("apps/macos/Sources/OrbitCore/IPC.swift",
                            ("orbit-macos", "OrbitCore IPC tests and onboarding state")),
                           ("conn/apps/ios/Conn/ConnPhoneApp.swift", ("conn-ios", "ConnCore.xcframework"))):
            with self.subTest(path=path), patch.object(check.shutil, "which", return_value=None):
                steps = self.profiled(path)
                local, deferred, inapplicable = self.sets(steps)
                self.assertEqual((local, inapplicable), (set(), {step}))
                code, out, document = self.task_run(steps)
                self.assertEqual((code, document["status"]), (2, "setup_failure"), out)
                results = self.results(document)
                self.assertEqual(results[step]["result"], "inapplicable")
                self.assertNotIn("reason", results[step])
                self.assertEqual(results[("task-check", "executed")]["failure"], "setup")
                self.assertIn("no check step ran", out)

    def test_a_blocked_macos_step_fails_beside_deferred_and_linux_only_steps(self):
        steps = [
            check.Step("orbit", "test", ".", ["true"], deferred=check.MAC_DEFERRED_REASON),
            check.Step("api-contract", "script", ".", ["true"], needs="linux (script)", kind="platform"),
            check.Step("orbit-macos", "ipc", ".", ["true"], needs="macos and Swift", kind="platform"),
        ]
        code, out, document = self.task_run(steps)
        self.assertEqual(code, 2, out)
        # Linux-only beside deferred passes; inapplicable alone, or nothing deferred, still fails.
        self.assertEqual(self.task_run(steps[:2])[0], 0)
        self.assertEqual(self.task_run(steps[1:2])[0], 2)
        self.assertEqual(self.task_run([])[0], 2)

    def test_a_prose_only_diff_still_runs_the_prose_check(self):
        steps = self.profiled("monorepo/README.md")
        self.assertEqual(self.sets(steps), ({("prose", "links in the changed prose")}, set(), set()))

    def test_a_failing_macos_step_still_fails(self):
        steps = [check.Step("conn-desktop", "test", ".", ["true"]),
                 check.Step("conn-desktop", "later", ".", ["true"]),
                 check.Step("orbit", "test", ".", ["true"], deferred=check.MAC_DEFERRED_REASON)]
        steps[0].argv = ["sh", "-c", "exit 3"]
        import contextlib
        import io
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(check.run_steps(steps, None, strict=True, task_check=True), 1)
        self.assertIn("PASS  [conn-desktop] later", out.getvalue())

    def test_trusted_change_keeps_the_mac_profile(self):
        with patch.object(check, "print_plan") as show:
            TaskCheckProfile.cli(self, "plan", "--task-check", "--paths", "monorepo/check.py")
        self.assertEqual(show.call_args.args[0], self.profiled("monorepo/check.py"))

    def test_the_linux_profile_is_unchanged(self):
        with patch.object(check, "IS_MAC", False), patch.object(check, "IS_LINUX", True):
            steps, _ = check.plan(["conn/apps/gpui/src/main.rs", "crates/hub/src/app.rs", "docs/openapi.json"],
                                  graphs=GRAPHS, workspace=WORKSPACE)
            check.task_check_profile(steps)
            self.assertEqual({(s.group, s.label, s.deferred) for s in steps if s.deferred},
                             {("contracts", "fetch (check-shape.sh is offline)", check.DEFERRED_REASON),
                              ("contracts", "exporter shape proofs (hub-openapi/check-shape.sh)", check.DEFERRED_REASON),
                              ("orbit", "test", check.DEFERRED_REASON),
                              ("orbit", "live NATS tests", check.DEFERRED_REASON),
                              ("contracts", "test", check.DEFERRED_REASON)})
            # Only deferred steps on Linux: no executed step, a setup failure.
            code, out, document = self.task_run([s for s in steps if s.deferred])
        self.assertEqual((code, document["status"]), (2, "setup_failure"), out)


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
