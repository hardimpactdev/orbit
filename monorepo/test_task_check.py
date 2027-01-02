"""monorepo/task-check.sh as Orbit's launchers run it, from the Instance's application folder: the Linux
executor's (a fresh environment, then Orbit's runtime profile) and the Mac's `vmpal exec` body (the guest
account's tool folders and Homebrew ahead of the system). Both launchers' shell is read from the agent's
sources, so a change there runs here. Scratch repositories hold a copy of the script and a stub check.py that
records its arguments and environment; HOME holds stub cargo, rustup and node."""

import argparse
import contextlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "monorepo/task-check.sh"
# The stub runs a nested bare `python3`, as check.py's steps and their tools do, and records what it resolved to.
STUB = """import os, shutil, subprocess, sys
shim = os.environ["PATH"].split(os.pathsep)[0]
nested = subprocess.run(["python3", "-c", "import os, sys; print(sys.version_info >= (3, 11), os.path.realpath(sys.executable))"],
                        capture_output=True, text=True).stdout.strip()
open(__file__ + ".python", "w").write("\\n".join([nested, os.path.realpath(sys.executable), shim,
                                                  oct(os.stat(shim).st_mode & 0o777)]))
open(__file__ + ".args", "w").write(" ".join(sys.argv[1:]))
open(__file__ + ".env", "w").write("\\n".join([os.environ["PATH"], os.environ.get("ORBIT_TEST_NATS_SERVER", "-"),
                                               os.environ.get("CARGO_BUILD_JOBS", "-"),
                                               shutil.which("vp") or "-"]))
# A scripted outcome: `check.py.exit` holds the exit code, and `check.py.report` a report to write for --report
# (with no such file, a stub report; with an empty one, none).
outcome = __file__ + ".exit"
code = int(open(outcome).read()) if os.path.exists(outcome) else 0
if "--report" in sys.argv:
    scripted = __file__ + ".report"
    text = open(scripted).read() if os.path.exists(scripted) else '{"stub": %d}' % code
    if text:
        open(sys.argv[sys.argv.index("--report") + 1], "w").write(text)
print("stub", *sys.argv[1:])
sys.exit(code)
"""
GIT_ENV = {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1", "GIT_AUTHOR_NAME": "t",
           "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_NAME": "t",
           "GIT_COMMITTER_EMAIL": "t@example.invalid", "PATH": "/usr/bin:/bin"}


def launcher(source, name):
    """A launcher's shell, as the agent's source holds it (`const NAME: &str = r#"..."#;`)."""
    text = (ROOT / source).read_text()
    match = re.search(rf'const\s+{name}\s*:\s*&\s*str\s*=\s*r#"(.*?)"#\s*;', text, re.S)
    assert match, f"{name} in {source}"
    return match.group(1)


# The Linux executor: `runuser -u agent -- env -i <unit variables> PATH=<system> /bin/bash -ec LAUNCH orbit-check
# <runtime profile>`, the command on standard input.
LINUX_LAUNCH = launcher("crates/agent/src/executor/instance/check.rs", "LAUNCH")
LINUX_SYSTEM_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
# The Mac: `vmpal exec /bin/bash -ec RUN_BODY orbit-check <folder> <command>`, in the guest account's environment.
MAC_RUN_BODY = launcher("crates/agent/src/macos/vmpal/check.rs", "RUN_BODY")
MAC_SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
USER_FOLDERS = (".vite-plus/bin", ".local/bin", ".local/share/orbit-python/bin", ".cargo/bin", ".bun/bin")


class LiveNatsPlanTests(unittest.TestCase):
    def orbit_steps(self, nats, server="/bin/true"):
        orbit = check.ci_plan.Plan(["orbit-proto", "orbit-hub"], [], [], False, False)
        outputs = {**orbit.outputs(), "nats_packages": nats}
        with patch.object(check, "selection", return_value=(orbit, check.surfaces.Selection())), \
                patch.object(check.ci_plan.Plan, "outputs", return_value=outputs), \
                patch.dict(os.environ, {"ORBIT_TEST_NATS_SERVER": server}):
            steps, _ = check.plan([])
        return {step.label: step for step in steps if step.group == "orbit"}

    def test_live_reuses_test_packages_and_appends_only_missing_packages(self):
        for nats, extra in [("orbit-hub", []), ("orbit-agent orbit-hub", ["-p", "orbit-agent"])]:
            with self.subTest(nats=nats):
                steps = self.orbit_steps(nats)
                live = steps["live NATS tests"]
                self.assertEqual(live.needs, "")
                packages = ["-p", "orbit-proto", "-p", "orbit-hub"]
                self.assertEqual([arg for arg in steps["test"].argv if arg.startswith("orbit-")],
                                 packages[1::2])
                self.assertEqual(live.argv, [*check.orbit_cargo(), "test", "--locked", *packages, *extra,
                                             "live_nats_", "--", "--ignored", "--test-threads=4"])

    def test_no_live_step_without_nats_packages(self):
        self.assertNotIn("live NATS tests", self.orbit_steps(""))

    def test_missing_server_keeps_live_step_skipped(self):
        live = self.orbit_steps("orbit-hub", server="")["live NATS tests"]
        self.assertEqual(live.needs, "nats-server (ORBIT_TEST_NATS_SERVER)")


class DirectTestReportTests(unittest.TestCase):
    """What a strict Linux task check runs and reports for changed crates, with a stub for every program."""

    def report(self, *paths):
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(io.StringIO()), \
                patch.object(check, "IS_LINUX", True), patch.object(check, "IS_MAC", False), \
                patch.object(check, "missing_tool", return_value=""), \
                patch.object(check, "run_program", return_value=(0, [])) as run:
            report = Path(folder) / "report.json"
            with patch.object(sys, "argv", ["check.py", "run", "--strict", "--task-check", "--report", str(report),
                                            "--paths", *paths]):
                self.assertEqual(check.main(), 0)
            steps = {s["step"]: s for s in json.loads(report.read_text())["steps"] if s["group"] == "orbit"}
        return steps, [call.args[1] for call in run.call_args_list]

    def test_direct_tests_pass_and_the_workspace_suite_is_skipped(self):
        steps, ran = self.report("crates/ext-tasks/src/lib.rs")
        self.assertEqual(steps[check.DIRECT_TEST_LABEL]["result"], "passed")
        self.assertNotIn(check.ACTION_CODES_LABEL, steps)
        self.assertEqual((steps["test"]["result"], steps["test"]["reason"]), ("skipped", check.DEFERRED_REASON))
        self.assertEqual([argv for argv in ran if "test" in argv or "nextest" in argv],
                         [["dev/cargo.sh", "test", "--locked", "-p", "orbit-ext-tasks", "--lib", "--bins"]])

        steps, ran = self.report("crates/redact/src/lib.rs")
        self.assertEqual(steps[check.DIRECT_TEST_LABEL]["result"], "passed")
        self.assertEqual(steps[check.ACTION_CODES_LABEL]["result"], "passed")
        self.assertEqual([argv for argv in ran if "test" in argv or "nextest" in argv], [
            ["dev/cargo.sh", "test", "--locked", "-p", "orbit-redact", "--lib", "--bins"],
            ["dev/cargo.sh", "test", "--locked", "-p", "orbit-agent", "--test", "action_codes"],
        ])

    def test_a_change_over_the_limit_reports_why_no_test_ran(self):
        crates = (
            "ext-ai-router", "ext-analytics", "ext-conn", "ext-documents", "ext-metrics", "ext-tasks",
            "ext-upcloud", "ext-vault", "extension", "github-api", "github-repository", "hub-databases", "orbit-bus",
        )
        steps, ran = self.report(*(f"crates/{name}/src/lib.rs" for name in crates))
        self.assertNotIn(check.DIRECT_TEST_LABEL, steps)
        self.assertEqual(
            (steps["test"]["result"], steps["test"]["reason"]),
            ("skipped", f"{check.DEFERRED_REASON}: 13 directly changed crates, over the limit of {check.DIRECT_TEST_LIMIT}"),
        )
        self.assertFalse([argv for argv in ran if argv[0] == "dev/cargo.sh" and argv[1] != "clippy"])


class AgentBusProofTests(unittest.TestCase):
    """The agent bus proof's verdict on what a real process prints and answers, with one program for each suite."""

    def output(self, suite, *names, ignored=(), failed=(), counts=None):
        module = check.AGENT_BUS_PROOF_SUITES[suite].modules[-1]
        names, ignored, failed = ([name if "::" in name else module + name for name in group]
                                  for group in (names, ignored, failed))
        lines = [f"test {name} ... ok" for name in names]
        lines += [f"test {name} ... ignored, needs a server" for name in ignored]
        lines += [f"test {name} ... FAILED" for name in failed]
        passed = len(names) if counts is None else counts
        verdict = "FAILED" if failed else "ok"
        return "\n".join(["running tests", *lines, "", f"test result: {verdict}. {passed} passed; {len(failed)} failed; "
                          f"{len(ignored)} ignored; 0 measured; 9 filtered out; finished in 0.01s", ""])

    def good(self, suite):
        return self.output(suite, *(check.AGENT_BUS_PROOF_SUITES[suite].required or ("one", "two")))

    def run_suites(self, **outcomes):
        """The exit code, the report and the log, where each suite prints and exits as `outcomes` says, or well."""
        steps = []
        for suite in check.AGENT_BUS_PROOF_SUITES:
            text, rc = outcomes.get(suite, (self.good(suite), 0))
            program = f"import sys; sys.stdout.write({text!r}); sys.exit({rc})"
            steps.append(check.Step("orbit", f"{check.AGENT_BUS_PROOF_LABEL} {suite}", ".",
                                    [sys.executable, "-c", program]))
        log = io.StringIO()
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(log), \
                patch.object(check, "IS_LINUX", True), patch.object(check, "IS_MAC", False), \
                patch.object(check, "report_head", return_value="a" * 40), \
                patch.object(check, "git", return_value=""):
            report = Path(folder) / "report.json"
            code = check.run_steps(steps, str(report), strict=True, task_check=True)
            return code, json.loads(report.read_text()), log.getvalue()

    def test_every_suite_is_reported_with_its_commit_and_counts(self):
        code, report, log = self.run_suites(orders=(self.output("orders", "one", ignored=["live"]), 0))
        self.assertEqual((code, report["status"]), (0, "passed"))
        steps = [s["step"] for s in report["steps"]]
        counts = {suite: f"{len(kind.required) or 2} passed, 0 failed, 0 ignored"
                  for suite, kind in check.AGENT_BUS_PROOF_SUITES.items()} | {"orders": "1 passed, 0 failed, 1 ignored"}
        self.assertEqual(steps, [f"agent bus proof {suite} at {'a' * 12}: {text}" for suite, text in counts.items()])
        for step in report["steps"]:
            self.assertEqual((step["result"], step["failure"], step["exit_code"]), ("passed", None, 0))
            self.assertIn("seconds", step)
            # What the Hub keeps of a label: 96 characters of a plain set.
            self.assertRegex(step["step"], r"\A[A-Za-z0-9 _.:/()\[\]+,#-]{1,96}\Z")
            self.assertIn(step["step"], log[log.index("5 passed"):])

    def test_a_missing_empty_or_failing_suite_fails_the_check(self):
        for suite, kind in check.AGENT_BUS_PROOF_SUITES.items():
            required = kind.required
            other = "bus" if suite != "bus" else "lane"
            cases = {
                "no test matched": (self.output(suite), 0),
                "all of them ignored": (self.output(suite, ignored=["live"]), 0),
                "no result": ("nothing ran", 0),
                "two results": (self.good(suite) * 2, 0),
                "another suite's tests": (self.good(other), 0),
                "more counted than named": (self.output(suite, *required, counts=len(required) + 1), 0),
                "a failed test": (self.output(suite, *required, failed=["broken"]), 101),
                "a failed test and a good exit": (self.output(suite, *required, failed=["broken"]), 0),
                "a crash after a good result": (self.good(suite), 101),
                "no build": ("error: could not compile", 101),
            }
            if required:
                cases["a named test is gone"] = (self.output(suite, *required[1:]), 0)
                cases["a named test is ignored"] = (self.output(suite, *required[1:], ignored=required[:1]), 0)
            for what, outcome in cases.items():
                with self.subTest(suite=suite, what=what):
                    code, report, log = self.run_suites(**{suite: outcome})
                    self.assertEqual((code, report["status"]), (1, "check_failure"))
                    self.assertEqual(report["failures"], {"check": 1, "setup": 0})
                    failed, = [s for s in report["steps"] if s["result"] == "failed"]
                    self.assertTrue(failed["step"].startswith(f"agent bus proof {suite} at "))
                    self.assertEqual(report["steps"][-1], failed, "nothing after it passes for run")
                    self.assertIn(f"FAIL  agent bus proof {suite}: ", log)

    def test_a_missing_environment_is_a_setup_failure_and_local_changes_are_named(self):
        code, report, _ = self.run_suites(bus=("no disk", 124))
        self.assertEqual((code, report["steps"][-1]["failure"]), (2, "setup"))
        step = check.Step("orbit", f"{check.AGENT_BUS_PROOF_LABEL} journal", ".",
                          [sys.executable, "-c", f"print({self.good('journal')!r})"])
        with contextlib.redirect_stdout(io.StringIO()), patch.object(check, "git", return_value=" M a.rs\n"), \
                patch.object(check, "report_head", return_value="b" * 40):
            rc, (entry,) = check.run_agent_bus_suite(step, step.argv, [])
        self.assertEqual((rc, entry["step"]), (0, f"agent bus proof journal at {'b' * 12}+changes: 2 passed, 0 failed, 0 ignored"))


def conn_server_steps(packages):
    orbit = check.ci_plan.Plan([], [], [], False, False)
    sel = check.surfaces.Selection(server=True, server_packages=packages)
    with patch.object(check, "selection", return_value=(orbit, sel)):
        steps, _ = check.plan([])
    return [s for s in steps if s.group == "conn-server"]


class ConnServerPlanTests(unittest.TestCase):
    def test_only_rust_uses_the_planners_server_packages(self):
        for packages, expected in [
            ({"conn-mcp"}, "conn-mcp"),
            ({"conn-server", "conn-mcp"}, "conn-mcp conn-server"),
            (set(), "--workspace"),
            ({"", "conn-mcp"}, "--workspace"),
        ]:
            with self.subTest(packages=packages):
                rust, flows = conn_server_steps(packages)
                self.assertEqual(rust.argv, ["tools/check.sh", "--group", "rust"])
                self.assertEqual(rust.env["CONN_SERVER_PACKAGES"], expected)
                self.assertEqual(rust.env["CARGO_INCREMENTAL"], "0")
                self.assertEqual(flows.argv, ["tools/check.sh", "--group", "flows"])
                self.assertNotIn("CONN_SERVER_PACKAGES", flows.env)


class ConnTimingTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        script = self.root / "tools/check.sh"
        script.parent.mkdir()
        script.write_text("""#!/bin/sh
set -eu
echo "$CONN_CHECK_TIMINGS_FILE" > path
echo "${CONN_SERVER_PACKAGES:-}" > packages
if [ -f fixture ]; then cp fixture "$CONN_CHECK_TIMINGS_FILE"; fi
exit "$STATUS"
""")
        script.chmod(0o755)

    @staticmethod
    def line(label, result="passed", seconds=0, **extra):
        return json.dumps({"label": label, "result": result, "seconds": seconds, **extra}) + "\n"

    def test_timing_label_round_trips_as_one_json_line(self):
        # Run the serializer alone, without starting the canary or invoking rustc.
        library = (ROOT / "conn/apps/server/tools/check-lib.sh").read_text()
        serializer = re.search(r"^record_timing\(\) \{.*?^\}", library, re.M | re.S).group()
        label = 'check "a\\b" café ' + "".join(map(chr, range(1, 32))) + "\x7f"
        path = self.root / "timings.jsonl"
        subprocess.run(["bash", "-eu", "-c", serializer + '\ntimings=$1\nrecord_timing "$2" passed 7',
                        "bash", str(path), label], check=True)
        line, = path.read_text().splitlines()
        self.assertEqual(json.loads(line), {"label": label, "result": "passed", "seconds": 7})

    def test_setup_exits_are_recorded_as_setup_failures(self):
        library = (ROOT / "conn/apps/server/tools/check-lib.sh").read_text()
        functions = "\n".join(re.search(rf"^{name}\(\) \{{.*?^\}}", library, re.M | re.S).group()
                              for name in ("record_timing", "setup_exit"))
        path = self.root / "timings.jsonl"
        subprocess.run(["bash", "-eu", "-c", functions + '\ntimings=$1\nrecord_timing a failed 3 setup\n'
                        'record_timing b failed 4 check\nrecord_timing c passed 5', "bash", str(path)], check=True)
        self.assertEqual([json.loads(line) for line in path.read_text().splitlines()], [
            {"label": "a", "result": "failed", "seconds": 3, "failure": "setup"},
            {"label": "b", "result": "failed", "seconds": 4, "failure": "check"},
            {"label": "c", "result": "passed", "seconds": 5}])
        classes = subprocess.run(
            ["bash", "-c", functions + '\nfor s in 1 2 11 101 124 126 127 129 130 134 137 139 143; do'
             ' setup_exit "$s" && printf "%s " "$s"; done'], capture_output=True, text=True, check=True).stdout
        self.assertEqual(classes.split(), ["124", "126", "127", "129", "130", "137", "143"])

    def test_setup_only_failures_report_a_setup_failure(self):
        document = self.run_report(self.line("cargo test", "failed", 9, failure="setup") + self.line("canary"), status=2)
        self.assertEqual((document["status"], document["exit_code"], document["failures"]),
                         ("setup_failure", 2, {"check": 0, "setup": 1}))
        self.assertEqual([(s["step"], s["result"], s["failure"]) for s in document["steps"]],
                         [("cargo test", "failed", "setup"), ("canary", "passed", None)])

    def test_a_check_failure_wins_over_setup_failures_in_the_timings(self):
        document = self.run_report(self.line("cargo clippy", "failed", 6, failure="setup")
                                   + self.line("cargo test", "failed", 9, failure="check")
                                   + self.line("canary"), status=1)
        self.assertEqual((document["status"], document["exit_code"], document["failures"]),
                         ("check_failure", 1, {"check": 1, "setup": 0}))
        self.assertEqual([(s["result"], s["failure"]) for s in document["steps"]],
                         [("failed", "setup"), ("failed", "check"), ("passed", None)])

    def test_timings_must_agree_on_the_failure_class(self):
        end = self.line("canary")
        for data, status in [
            (self.line("test", "failed", failure="setup") + end, 1),   # setup alone is exit 2
            (self.line("test", "failed", failure="check") + end, 2),   # a check failure is exit 1
            (self.line("test", "failed") + end, 2),                    # no class: a check failure
            (self.line("test", "failed", failure="flaky") + end, 1),
            (self.line("test", "failed", failure=None) + end, 1),
            (self.line("test", "passed", failure="check") + end, 0),
            (self.line("test", "skipped", failure="setup") + end, 0),
        ]:
            with self.subTest(data=data, status=status):
                document = self.run_report(data, status)
                outer, = document["steps"]
                self.assertEqual((outer["step"], outer["exit_code"]), ("tools/check.sh --group rust", status))

    def run_report(self, data, status=0, *, step=None):
        if data is not None:
            (self.root / "fixture").write_text(data)
        if step is None:
            step = check.Step("conn-server", "tools/check.sh --group rust", str(self.root),
                              ["tools/check.sh", "--group", "rust"])
        step.cwd = str(self.root)
        step.env["STATUS"] = str(status)
        report = self.root / "report.json"
        with contextlib.redirect_stdout(io.StringIO()):
            code = check.run_steps([step], str(report), strict=True, task_check=True)
        document = json.loads(report.read_text())
        self.assertEqual(code, document["exit_code"])
        self.assertFalse(Path((self.root / "path").read_text().strip()).exists())
        return document

    def test_scoped_rust_step_keeps_packages_when_collecting_timings(self):
        rust, _ = conn_server_steps({"conn-mcp"})
        document = self.run_report(self.line("cargo test", seconds=7) + self.line("canary"), step=rust)
        self.assertEqual((self.root / "packages").read_text().strip(), "conn-mcp")
        self.assertEqual([(s["step"], s["seconds"]) for s in document["steps"]], [("cargo test", 7), ("canary", 0)])

    def test_report_expands_checks_in_order_and_keeps_skips(self):
        document = self.run_report(self.line("cargo test", seconds=21) + self.line("cargo deny", "skipped")
                                   + self.line("canary", seconds=1))
        self.assertEqual(document["status"], "passed")
        self.assertEqual(document["steps"], [
            {"group": "conn-server", "step": name, "result": result, "failure": None, "seconds": seconds}
            for name, result, seconds in [("cargo test", "passed", 21), ("cargo deny", "skipped", 0),
                                          ("canary", "passed", 1)]])

    def test_multiple_failed_checks_count_as_one_failed_command(self):
        document = self.run_report(self.line("cargo clippy", "failed", 6) + self.line("cargo test", "failed", 9)
                                   + self.line("canary"), status=1)
        self.assertEqual((document["status"], document["failures"]), ("check_failure", {"check": 1, "setup": 0}))
        self.assertEqual([(s["result"], s["failure"]) for s in document["steps"]],
                         [("failed", "check"), ("failed", "check"), ("passed", None)])

    def test_missing_malformed_incomplete_or_contradictory_timings_keep_outer_step(self):
        end = self.line("canary")
        for data, status in [(None, 0), ("", 1), (self.line("fmt"), 0), ("{bad json\n" + end, 0),
                             ("{}\n" + end, 1), (self.line("test", seconds=True) + end, 0),
                             (self.line("test", seconds=-1) + end, 0), (self.line("test", "ok") + end, 0),
                             (self.line("test", "failed") + end, 0), (end, 1)]:
            with self.subTest(data=data, status=status):
                document = self.run_report(data, status)
                self.assertEqual(document["exit_code"], status)
                outer, = document["steps"]
                self.assertEqual((outer["step"], outer["exit_code"]), ("tools/check.sh --group rust", status))
                self.assertIn("seconds", outer)

    def test_receipt_cap_does_not_hide_failures_from_totals_or_verdict(self):
        lines = "".join(self.line(f"check {i}") for i in range(64))
        # The lockfile guard still runs after the failed command, even when both failures fall outside the receipt.
        with patch.object(check, "LOCKFILES", ["Cargo.lock"]), patch.object(check, "digest", side_effect=["a", "b"]):
            document = self.run_report(lines + self.line("canary", "failed"), status=1)
        self.assertEqual([s["step"] for s in document["steps"]], [f"check {i}" for i in range(64)])
        self.assertEqual(document["failures"], {"check": 1, "setup": 1})
        self.assertEqual(document["exit_code"], 1)


class MacDesktopRunTests(unittest.TestCase):
    @patch.object(check, "IS_LINUX", False)
    @patch.object(check, "IS_MAC", True)
    def test_plain_run_executes_desktop_tests(self):
        steps = check.cargo_group("conn-desktop", "conn/apps/gpui", None, False)
        with patch.object(check, "plan", return_value=(steps, {})), contextlib.redirect_stdout(io.StringIO()), \
                patch.object(check, "run_program", return_value=(0, [])) as run, \
                patch.object(sys, "argv", ["check.py", "run", "--paths", "conn/apps/gpui/src/main.rs"]):
            self.assertEqual(check.main(), 0)
        self.assertIn(["cargo", "test", "--locked", "--workspace"], [call.args[1] for call in run.call_args_list])


class StaticLaneTests(unittest.TestCase):
    def execute(self, steps, run):
        with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(io.StringIO()), \
                patch.object(check, "IS_LINUX", True), patch.object(check, "IS_MAC", False), \
                patch.object(check, "run_program", side_effect=run):
            report = Path(folder) / "report.json"
            code = check.run_steps(steps, str(report), strict=True, task_check=True)
            return code, json.loads(report.read_text())

    def test_static_validators_overlap_before_serial_builds_in_plan_order(self):
        import threading
        first = check.Step("orbit", "fmt", ".", ["cargo", "fmt", "--check"])
        second = check.Step("hub-inventory", "callers", ".", ["true"])
        builds = [check.Step("orbit", label, ".", ["true"]) for label in ("clippy", "test")]
        finished = []
        ready = threading.Event()

        def run(step, argv, timings):
            if step == first:
                self.assertTrue(ready.wait(5))
            elif step == second:
                finished.append(step)
                ready.set()
                return 0, []
            else:
                self.assertEqual(finished, [second, first, *builds[:builds.index(step)]])
            finished.append(step)
            return 0, []

        code, report = self.execute([*builds, first, second], run)
        self.assertEqual(code, 0)
        self.assertEqual([s["step"] for s in report["steps"]], ["fmt", "callers", "clippy", "test"])
        for group, label in (("api-contract", "operations against docs/openapi.json"), ("orbit-docs", "flows check"),
                             ("hub-inventory", "inventory (no catalogue)"),
                             ("hub-inventory", "gate test names"), ("tooling", "actionlint")):
            self.assertTrue(check.static_step(check.Step(group, label, ".", ["true"])))
        self.assertFalse(check.static_step(check.Step("orbit-docs", "flows data current", ".", ["true"])))

    def test_static_failure_cancels_pending_work_and_keeps_exit_class(self):
        build = check.Step("orbit", "test", ".", ["true"])
        validators = [check.Step("tooling", "actionlint", ".", ["true"]) for _ in range(10)]
        for rc, code, failure in ((1, 1, "check"), (124, 2, "setup")):
            calls = []

            def fail(step, argv, timings):
                calls.append(step)
                return rc, []

            with self.subTest(rc=rc):
                status, report = self.execute([build, *validators], fail)
                self.assertNotIn(build, calls)
                self.assertTrue(1 <= len(calls) <= 4)
                self.assertEqual((status, report["exit_code"]), (code, code))
                self.assertEqual([s["failure"] for s in report["steps"]], [failure] * len(calls))

    def test_concurrent_check_failure_wins_over_setup_failure(self):
        import threading
        barrier = threading.Barrier(2, timeout=5)

        def run(step, argv, timings):
            barrier.wait()
            return (124 if step.label == "callers" else 1), []

        steps = [check.Step("hub-inventory", label, ".", ["true"]) for label in ("callers", "gate test names")]
        status, report = self.execute(steps, run)
        self.assertEqual((status, report["failures"]), (1, {"setup": 1, "check": 1}))
        self.assertEqual([s["failure"] for s in report["steps"]], ["setup", "check"])


class ChangedPathsTests(unittest.TestCase):
    """What `--since`, task-check.sh's selector, reads in a scratch repository, and what it makes a task check run."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.git("init", "-q", "-b", "work")
        for path in ("docs/openapi.json", "gone.md", "kept.md"):
            self.write(path, "base")
        (self.root / ".gitignore").write_text("ignored\n")
        self.base = self.commit()
        self.write("contracts/conn-me.json", "branch")
        self.commit()
        patcher = patch.object(check, "ROOT", self.root)
        patcher.start()
        self.addCleanup(patcher.stop)

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.root, env=GIT_ENV, check=True, capture_output=True,
                              text=True).stdout.strip()

    def write(self, path, text):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "x")
        return self.git("rev-parse", "HEAD")

    def paths(self, **selector):
        return check.changed_paths(argparse.Namespace(**{"paths": None, "diff": None, "since": None,
                                                         "worktree": False, "report": None, **selector}))

    def test_a_clean_tree_is_the_commit_range(self):
        self.assertEqual(self.paths(since=self.base), ["contracts/conn-me.json"])
        self.assertEqual(self.paths(since=self.base), self.paths(diff=f"{self.base}..HEAD"))

    def test_commits_and_every_uncommitted_change_count(self):
        self.write("docs/openapi.json", "unstaged")
        self.write("kept.md", "staged")
        self.git("add", "kept.md")
        (self.root / "gone.md").unlink()
        self.write("new folder/untracked.rs", "new")
        self.write("ignored", "never")
        self.write("report.json", "")
        dirty = ["contracts/conn-me.json", "docs/openapi.json", "gone.md", "kept.md", "new folder/untracked.rs"]
        self.assertEqual(self.paths(since=self.base, report=str(self.root / "report.json")), dirty)
        self.assertEqual(self.paths(since=self.base), sorted([*dirty, "report.json"]))
        # Committed, the same change is the same selection.
        (self.root / "report.json").unlink()
        self.commit()
        self.assertEqual(self.paths(since=self.base), dirty)

    def test_an_uncommitted_hub_api_change_runs_its_contract_check(self):
        for path in ("docs/openapi.json", "contracts/new-fixture.json"):  # modified, untracked
            with self.subTest(path):
                self.git("reset", "-q", "--hard", self.base)
                self.write(path, "{}")
                paths = self.paths(since=self.base)
                self.assertEqual(paths, [path])
                with tempfile.TemporaryDirectory() as folder, contextlib.redirect_stdout(io.StringIO()) as out, \
                        patch.object(check, "ROOT", ROOT), patch.object(check, "changed_paths", return_value=paths), \
                        patch.object(check, "IS_LINUX", True), patch.object(check, "IS_MAC", False), \
                        patch.dict(os.environ, {"PATH": f"{folder}{os.pathsep}{os.environ['PATH']}"}), \
                        patch.object(check, "missing_tool", return_value=""), \
                        patch.object(check, "run_program", return_value=(0, [])) as run, \
                        patch.object(sys, "argv", ["check.py", "run", "--strict", "--task-check", "--since", self.base,
                                                   "--report", f"{folder}/r.json"]):
                    # The plan asks `node` for its version: a stub answers, whatever this machine has.
                    node = Path(folder) / "node"
                    node.write_text("#!/bin/sh\necho 24\n")
                    node.chmod(0o755)
                    self.assertEqual(check.main(), 0, out.getvalue())
                    steps = json.loads(Path(f"{folder}/r.json").read_text())["steps"]
                self.assertEqual(sum(c.args[1] == ["contracts/check-hub-api.sh"] for c in run.call_args_list), 1)
                self.assertEqual([s["result"] for s in steps if s["step"].startswith("contracts/check-hub-api.sh")],
                                 ["passed"])
                self.git("clean", "-qfd")


class HubContractTests(unittest.TestCase):
    def test_generator_reuses_the_workspace_target_and_job_budget(self):
        # Record Cargo's inputs without compiling. The negative copy's override must stay local.
        script = r"""
        set -euo pipefail
        . contracts/check-hub-lib.sh
        [[ ${cargo_cmd[0]} == "$repo/dev/cargo.sh" ]]
        record() { echo "${PWD#"$repo"/}|${CARGO_TARGET_DIR-unset}|$CARGO_BUILD_JOBS|$CARGO_INCREMENTAL|$*"; }
        cargo_cmd=(record)
        gen
        run_in "$repo/conn" /negative test --locked
        gen --check --document served.json
        run_in "$repo/conn" "" test --locked
        """
        for overrides, inherited, client in (
            ({}, "unset", "unset"),
            ({"CARGO_TARGET_DIR": "/warm"}, "/warm", "/warm"),
            ({"CARGO_TARGET_DIR": "/warm", "CONN_HUB_API_TARGET": "/client"}, "/warm", "/client"),
        ):
            with self.subTest(overrides=overrides):
                env = {"PATH": os.environ["PATH"], "CARGO_BUILD_JOBS": "5", **overrides}
                result = subprocess.run(["bash", "-c", script], cwd=ROOT, env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                generator = f"conn/apps/server/crates/conn-hub-api|{client}|5|0|run --locked -q --features gen --"
                self.assertEqual(result.stdout.splitlines(), [
                    generator, "conn|/negative|5|0|test --locked",
                    generator + " --check --document served.json", f"conn|{inherited}|5|0|test --locked",
                ])


class SerialStepsTests(unittest.TestCase):
    def test_no_two_builds_or_tests_overlap(self):
        """Every step of a wide change that is not a quick static check runs alone, the static ones done."""
        with patch.object(check, "IS_LINUX", True), patch.object(check, "IS_MAC", False):
            steps, _ = check.plan(["docs/openapi.json", "contracts/hub-shared-operations/src/wire.rs",
                                   "conn/apps/server/src/main.rs", "crates/hub/src/app.rs"])
            steps = [s for s in check.task_check_profile(steps) if not s.deferred and not s.needs]
            static = [s for s in steps if check.static_step(s)]
            for s in static:
                self.assertFalse({"clippy", "test", "build", "run", "nextest", "swift"} & set(s.argv), s.argv)
                self.assertFalse(s.argv[0].endswith((".sh", "cargo-nextest")), s.argv)
            heavy = [s for s in steps if not check.static_step(s)]
            self.assertIn(["contracts/check-hub-api.sh"], [s.argv for s in heavy])
            running, order, overlaps = set(), [], []

            def run(step, argv, timings):
                running.add(id(step))
                if not check.static_step(step) and len(running) > 1:
                    overlaps.append(step.label)
                time.sleep(0.002)
                order.append(id(step))
                running.discard(id(step))
                return 0, []

            with patch.object(check, "run_program", side_effect=run), contextlib.redirect_stdout(io.StringIO()), \
                    patch.object(check, "missing_tool", return_value=""):
                self.assertEqual(check.run_steps(steps, None, strict=True, task_check=True), 0)
        self.assertEqual(overlaps, [])
        self.assertEqual(order[len(static):], [id(s) for s in heavy])


class TaskCheckTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.repo = self.tmp / "workspace"
        (self.repo / "monorepo").mkdir(parents=True)
        (self.repo / "docs").mkdir()
        shutil.copy(SCRIPT, self.repo / "monorepo/task-check.sh")
        (self.repo / "monorepo/check.py").write_text(STUB)
        self.home = self.tmp / "home"
        self.runtime = self.tmp / "runtime/bin"
        self.runtime.mkdir(parents=True)
        self.tools(["cargo", "rustup", "node"])
        self.git("init", "-q", "-b", "work")
        # The script, the stub and its records are not the change under test.
        (self.repo / ".git/info/exclude").write_text("/monorepo/\n")
        self.first = self.commit("docs/a.md", "a")
        self.second = self.commit("docs/b.md", "b")

    def tools(self, names):
        bin_dir = self.home / ".cargo/bin"
        if bin_dir.exists():
            shutil.rmtree(bin_dir)
        bin_dir.mkdir(parents=True)
        for name in names:
            (bin_dir / name).write_text("#!/bin/sh\nexit 0\n")
            (bin_dir / name).chmod(0o755)

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, env=GIT_ENV, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, path, text):
        (self.repo / path).write_text(text)
        self.git("add", path)
        self.git("commit", "-qm", text)
        return self.git("rev-parse", "HEAD")

    def run_check(self, *args, base=None, mac=False, nats=None, tmpdir=None, report_path=None):
        # The documented command, started from a `docs` application folder.
        command = " ".join(["cd", shlex.quote(str(self.repo)), "&&"]
                           + ([f"TASK_CHECK_BASE={shlex.quote(base)}"] if base is not None else [])
                           + ([f"TMPDIR={shlex.quote(tmpdir)}"] if tmpdir is not None else [])
                           + ([f"ORBIT_CHECK_REPORT_PATH={shlex.quote(report_path)}"] if report_path is not None else [])
                           + ["monorepo/task-check.sh", *map(shlex.quote, args)])
        folder = str(self.repo / "docs")
        if mac:
            env = {"HOME": str(self.home), "USER": "agent", "PATH": MAC_SYSTEM_PATH}
            if nats:
                env["ORBIT_TEST_NATS_SERVER"] = nats
            run = subprocess.run(["/usr/bin/env", "-i", *[f"{k}={v}" for k, v in env.items()], "/bin/bash", "-ec",
                                  MAC_RUN_BODY, "orbit-check", folder, command], capture_output=True, text=True)
            # The body exits 0 and reports the command's status as its last line of standard error.
            self.assertEqual(run.returncode, 0, run.stderr)
            code, out = int(run.stderr.strip().splitlines()[-1]), run.stdout
        else:
            # A runtime profile like Orbit's: its runtime folders first, then the inherited PATH.
            profile = self.tmp / "90-orbit-runtime.sh"
            profile.write_text(f'PATH={self.runtime}:/opt/orbit-runtime/bin:$PATH\nexport PATH VP_HOME=/x\n'
                               + (f"export ORBIT_TEST_NATS_SERVER={shlex.quote(nats)}\n" if nats else ""))
            env = {"HOME": str(self.home), "XDG_RUNTIME_DIR": "/run/user/1000", "CARGO_BUILD_JOBS": "3",
                   "USER": "agent", "LOGNAME": "agent", "PATH": LINUX_SYSTEM_PATH}
            run = subprocess.run(["/usr/bin/env", "-i", *[f"{k}={v}" for k, v in env.items()], "/bin/bash", "-ec",
                                  LINUX_LAUNCH, "orbit-check", str(profile)], cwd=folder, input=command,
                                 capture_output=True, text=True)
            code, out = run.returncode, run.stdout + run.stderr
        recorded = self.repo / "monorepo/check.py.args"
        args_seen = recorded.read_text() if recorded.exists() else None
        if recorded.exists():
            recorded.unlink()
        return code, out, args_seen

    def seen_env(self):
        path, nats, jobs, self.vp = (self.repo / "monorepo/check.py.env").read_text().split("\n")
        return path.split(":"), nats, jobs

    def test_both_launchers_keep_their_path_and_environment(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        for folder in USER_FOLDERS:
            (self.home / folder).mkdir(parents=True, exist_ok=True)
        user = [str(self.home / folder) for folder in USER_FOLDERS]
        # The same tool in Orbit's managed runtime and the user's folder: the runtime's wins on Linux.
        for vp in (self.runtime / "vp", self.home / ".vite-plus/bin/vp"):
            vp.write_text("#!/bin/sh\nexit 0\n")
            vp.chmod(0o755)
        launchers = {
            # Orbit's runtime profile and managed user tool folders ahead of the system, as the Linux launcher leaves PATH.
            "linux": [
                str(self.runtime),
                "/opt/orbit-runtime/bin",
                str(self.home / ".cargo/bin"),
                str(self.home / ".bun/bin"),
                str(self.home / ".local/bin"),
                *LINUX_SYSTEM_PATH.split(":"),
            ],
            # The user's tool folders, then Homebrew ahead of the system, as the Mac's body sets PATH.
            "mac": [*user, "/opt/homebrew/bin", "/opt/homebrew/sbin", *MAC_SYSTEM_PATH.split(":")],
        }
        for name, inherited in launchers.items():
            for mode, expected in (((), "run --strict --task-check"), (("--plan",), "plan --task-check")):
                with self.subTest(launcher=name, mode=expected):
                    code, out, seen = self.run_check(*mode, mac=name == "mac", nats="nats://127.0.0.1:4222")
                    self.assertEqual((code, seen), (0, f"{expected} --since {self.first}"), out)
                    path, nats, jobs = self.seen_env()
                    # The private python3 link, the launcher's PATH in its order, the user's tool folders it
                    # lacks, then the fallbacks not already there; each folder once, no relative entry.
                    rest = [d for d in (*user, "/opt/orbit-runtime/bin", "/usr/local/bin", "/usr/bin", "/bin",
                                        "/opt/homebrew/bin", "/opt/homebrew/sbin") if d not in inherited]
                    self.assertEqual(path[1:], [*inherited, *rest])
                    # Both launchers clear TMPDIR, so the link is under /tmp.
                    self.assertTrue(path[0].startswith("/tmp/task-check."), path[0])
                    self.assertEqual(self.vp, str((self.runtime if name == "linux" else self.home / ".vite-plus/bin") / "vp"))
                    self.assertEqual(nats, "nats://127.0.0.1:4222")
                    self.assertEqual(jobs, "3" if name == "linux" else "-")

    def test_a_relative_or_empty_path_entry_is_dropped(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        command = f"cd {shlex.quote(str(self.repo))} && monorepo/task-check.sh"
        run = subprocess.run(["/usr/bin/env", "-i", f"HOME={self.home}", "PATH=.::bin:/usr/bin:/bin:/usr/bin",
                              "/bin/bash", "-e", "-c", command], capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        path, _, _ = self.seen_env()
        self.assertEqual(path[1:3 + len(USER_FOLDERS)], ["/usr/bin", "/bin"] + [str(self.home / folder) for folder in USER_FOLDERS])
        self.assertEqual(len(path), len(set(path)))
        self.assertTrue(all(entry.startswith("/") for entry in path), path)

    def test_the_remote_main_ref_is_the_base(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        code, out, seen = self.run_check()
        self.assertEqual(code, 0, out)
        self.assertEqual(seen, f"run --strict --task-check --since {self.first}")
        code, out, seen = self.run_check("--plan")
        self.assertEqual((code, seen), (0, f"plan --task-check --since {self.first}"), out)

    def test_a_missing_remote_main_fails_even_with_a_local_branch_of_that_name(self):
        # A resumed task branch has only its own remote branch; neither it nor a local `origin/main`
        # branch stands in for main.
        self.git("branch", "origin/main", self.first)
        self.git("branch", "main", self.first)
        self.git("update-ref", "refs/remotes/origin/task-7", self.first)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (2, None), out)
        self.assertIn("no refs/remotes/origin/main in this clone", out)

    def test_uncommitted_changes_are_checked_without_a_commit(self):
        for main in (self.first, self.second):  # beside the branch's own commit, and with none yet
            self.git("update-ref", "refs/remotes/origin/main", main)
            for path in ("docs/a.md", "docs/new.md"):  # modified, then untracked
                with self.subTest(main=main, path=path):
                    (self.repo / path).write_text("edited")
                    before = self.git("status", "--porcelain"), self.git("rev-parse", "HEAD")
                    code, out, seen = self.run_check()
                    self.assertEqual((code, seen), (0, f"run --strict --task-check --since {main}"), out)
                    self.assertIn("plus uncommitted changes", out)
                    self.assertEqual((self.git("status", "--porcelain"), self.git("rev-parse", "HEAD")), before)
                    self.assertEqual((self.repo / path).read_text(), "edited")
                    self.git("checkout", "-q", ".")
                    self.git("clean", "-qfd", "docs")

    def test_untracked_only_work_counts_when_git_status_hides_it(self):
        self.git("update-ref", "refs/remotes/origin/main", self.second)
        self.git("config", "status.showUntrackedFiles", "no")
        (self.repo / "docs/new.md").write_text("new")
        self.assertEqual(self.git("status", "--porcelain"), "")
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (0, f"run --strict --task-check --since {self.second}"), out)
        self.assertIn("plus uncommitted changes", out)

    def test_head_already_in_the_base_fails(self):
        self.git("update-ref", "refs/remotes/origin/main", self.second)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (2, None), out)
        self.assertIn("is already in refs/remotes/origin/main", out)
        self.assertIn("the working tree is clean: nothing to check", out)
        code, out, seen = self.run_check(base=self.second)
        self.assertEqual((code, seen), (2, None), out)
        self.assertIn("is already in TASK_CHECK_BASE", out)
        self.assertIn("the working tree is clean: nothing to check", out)

    def test_stale_base_fails_as_check_failure_before_check_py(self):
        # Create two newer commits on a separate main branch so `work` (at self.second) is diverged behind main.
        self.git("checkout", "-q", "-b", "main", self.first)
        self.commit("docs/m1.md", "m1")
        main_tip = self.commit("docs/m2.md", "m2")
        self.git("checkout", "-q", "work")
        self.git("update-ref", "refs/remotes/origin/main", main_tip)

        report = self.tmp / "stale-report.json"
        for mac in (False, True):
            with self.subTest(case="diverged-origin-main", mac=mac):
                code, out, seen = self.run_check("--report", str(report), mac=mac)
                self.assertEqual((code, seen), (1, None), out)
                self.assertIn(f"is 2 commit(s) behind refs/remotes/origin/main ({main_tip}; merge base {self.first})", out)
                document = json.loads(report.read_text())
                self.assertEqual({k: document[k] for k in ("head", "status", "exit_code", "failures")},
                                 {"head": self.second, "status": "check_failure", "exit_code": 1,
                                  "failures": {"check": 1, "setup": 0}})
                (step,) = document["steps"]
                self.assertEqual((step["group"], step["step"], step["result"], step["failure"]),
                                 ("task-check", "base current", "failed", "check"))
                self.assertIn("merge refs/remotes/origin/main into this branch and re-run", step["message"])

        # `--plan` also refuses a stale base before invoking check.py.
        code, out, seen = self.run_check("--plan")
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn("is 2 commit(s) behind refs/remotes/origin/main", out)

        # Pinned TASK_CHECK_BASE catches the same drift and names TASK_CHECK_BASE.
        code, out, seen = self.run_check("--report", str(report), base=main_tip)
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn(f"is 2 commit(s) behind TASK_CHECK_BASE ({main_tip}; merge base {self.first})", out)
        self.assertEqual(json.loads(report.read_text())["status"], "check_failure")

        # Uncommitted edits on a commit strictly behind base also fail fast before compiling.
        self.git("checkout", "-q", "-b", "behind", self.first)
        (self.repo / "docs/uncommitted.md").write_text("dirty")
        code, out, seen = self.run_check("--report", str(report))
        self.assertEqual((code, seen), (1, None), out)
        self.assertIn(f"is 2 commit(s) behind refs/remotes/origin/main ({main_tip}; merge base {self.first})", out)
        self.assertEqual(json.loads(report.read_text())["status"], "check_failure")
        (self.repo / "docs/uncommitted.md").unlink()
        self.git("checkout", "-q", "work")

        # Merging origin/main into the branch brings HEAD current and passes through to check.py with --since main_tip.
        self.git("merge", "-q", "--no-edit", main_tip)
        code, out, seen = self.run_check("--report", str(report))
        self.assertEqual((code, seen), (0, f"run --strict --task-check --since {main_tip} --report {report}"), out)
        self.assertEqual(json.loads(report.read_text()), {"stub": 0})

    def test_a_pinned_base_must_be_a_full_known_commit_id(self):
        code, out, seen = self.run_check(base=self.first)
        self.assertEqual((code, seen), (0, f"run --strict --task-check --since {self.first}"), out)
        for base, message in ((self.first[:12], "full 40-character commit id"), ("main", "full 40-character"),
                              ("f" * 40, "is not a commit in this clone"),
                              (self.first + "\nrm -rf /", "full 40-character")):
            with self.subTest(base=base):
                code, out, seen = self.run_check(base=base)
                self.assertEqual((code, seen), (2, None), out)
                self.assertIn(message, out)

    def test_unrelated_history_fails(self):
        self.git("checkout", "-q", "--orphan", "other")
        other = self.commit("docs/c.md", "c")
        self.git("checkout", "-q", "work")
        self.git("update-ref", "refs/remotes/origin/main", other)
        code, out, seen = self.run_check()
        self.assertEqual((code, seen), (2, None), out)
        self.assertIn("shares no history", out)

    def test_missing_platform_tools_fail_before_any_check(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        system = [d for d in ("/usr/local/bin", "/usr/bin", "/bin") if (Path(d) / "cargo").exists()]
        if not system:
            self.tools(["rustup", "node"])
            code, out, seen = self.run_check()
            self.assertEqual((code, seen), (2, None), out)
            self.assertIn("needs cargo", out)
        self.tools(["cargo", "rustup", "node"])
        bin_dir = self.home / ".cargo/bin"

        def old_python(name):
            (bin_dir / name).write_text("#!/bin/sh\n[ \"$1\" = --version ] && echo 'Python 3.10.12'\nexit 1\n")
            (bin_dir / name).chmod(0o755)

        # An old python3 first on PATH (a Mac's /usr/bin/python3; the Mac launcher puts the user's folders first):
        # a newer python3.1x is selected instead, and a nested bare `python3` in a step resolves to that one
        # through a private link, removed afterwards.
        old_python("python3")
        newer = [n for n in ("python3.15", "python3.14", "python3.13", "python3.12", "python3.11")
                 if any((Path(d) / n).exists() for d in ("/usr/local/bin", "/usr/bin", "/bin", "/opt/homebrew/bin"))]
        if newer:
            code, out, seen = self.run_check(mac=True)
            self.assertEqual((code, seen), (0, f"run --strict --task-check --since {self.first}"), out)
            nested, selected, shim, mode = (self.repo / "monorepo/check.py.python").read_text().splitlines()
            self.assertEqual(nested, f"True {selected}")
            self.assertNotEqual(Path(selected).parent, self.home / ".cargo/bin")
            self.assertEqual(mode, "0o700")
            self.assertFalse(Path(shim).exists(), "the private python3 link outlives the run")
        # Every candidate too old: the check fails before running anything.
        for name in ("python3.15", "python3.14", "python3.13", "python3.12", "python3.11"):
            old_python(name)
        code, out, seen = self.run_check(mac=True)
        self.assertEqual((code, seen), (2, None), out)
        self.assertIn("needs Python 3.11 or later", out)
        self.assertIn("3.10.12", out)

    def test_it_runs_on_bash_3_2(self):
        # A Mac's /bin/bash is 3.2: no Bash 4 expansions or builtins.
        text = SCRIPT.read_text()
        for construct in ("@Q}", "@E}", "@P}", "mapfile", "readarray", "declare -A", "local -n", ",,}", "^^}", "&>>",
                          "${!", "coproc"):
            self.assertNotIn(construct, text)
        for mac in (False, True):
            code, out, _ = self.run_check(base="not a commit", mac=mac)
            self.assertEqual(code, 2)
            self.assertIn(r"not not\ a\ commit", out)

    def test_it_takes_no_other_argument(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        for args in (("--diff", "x..y"), ("--report",), ("--report", ""), ("--plan", "--report", "r.json"),
                     ("--report", "r.json", "--plan"), ("--plan", "x")):
            with self.subTest(args=args):
                code, out, seen = self.run_check(*args)
                self.assertEqual((code, seen), (2, None), out)
                self.assertIn("usage:", out)

    def test_report_is_forwarded_to_the_strict_run(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        report = self.tmp / "out/report.json"
        report.parent.mkdir()
        report.write_text("stale")
        for mac in (False, True):
            with self.subTest(mac=mac):
                code, out, seen = self.run_check("--report", str(report), mac=mac)
                self.assertEqual((code, seen),
                                 (0, f"run --strict --task-check --since {self.first} --report {report}"), out)
                self.assertEqual(json.loads(report.read_text()), {"stub": 0})
        # A relative path is the caller's: the launcher starts in the `docs` application folder, and the
        # documented command changes to the checkout first.
        code, out, seen = self.run_check("--report", "rel.json")
        self.assertEqual((code, seen),
                         (0, f"run --strict --task-check --since {self.first} --report {self.repo.resolve() / 'rel.json'}"), out)

    def test_environment_report_is_used_unless_explicit(self):
        default = self.tmp / "environment report.json"
        explicit = self.tmp / "explicit.json"
        for mac in (False, True):
            for args, target in (((), default), (("--report", str(explicit)), explicit)):
                with self.subTest(mac=mac, args=args):
                    code, out, seen = self.run_check(*args, base=self.first, mac=mac, report_path=str(default))
                    self.assertEqual(code, 0, out)
                    self.assertEqual(seen, f"run --strict --task-check --since {self.first} --report {target}")
                    self.assertEqual(json.loads(target.read_text()), {"stub": 0})
                    target.unlink()
                    self.assertFalse(default.exists())

    def test_check_py_exit_codes_pass_through(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        report = self.tmp / "report.json"
        for status in (0, 1, 2):
            with self.subTest(status=status):
                (self.repo / "monorepo/check.py.exit").write_text(str(status))
                self.assertEqual(self.run_check()[0], status)
                self.assertEqual(self.run_check("--report", str(report))[0], status)
                self.assertEqual(json.loads(report.read_text()), {"stub": status})

    def test_a_crash_or_missing_report_is_a_setup_failure(self):
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        report = self.tmp / "report.json"
        # Killed by a signal, or any status outside the contract: no verdict, exit 2.
        (self.repo / "monorepo/check.py.exit").write_text("137")
        code, out, _ = self.run_check("--report", str(report))
        self.assertEqual(code, 2, out)
        self.assertIn("status 137", out)
        self.assertEqual(json.loads(report.read_text())["status"], "setup_failure")
        # Exit 1 with an empty report (check.py crashed before its verdict): a setup failure, not a check failure.
        (self.repo / "monorepo/check.py.exit").write_text("1")
        (self.repo / "monorepo/check.py.report").write_text("")
        code, out, _ = self.run_check("--report", str(report))
        self.assertEqual(code, 2, out)
        self.assertIn("without writing the report", out)
        self.assertEqual(json.loads(report.read_text())["failures"], {"check": 0, "setup": 1})

    def test_an_unusable_tmpdir_is_a_setup_failure_with_a_report(self):
        # A missing or unwritable TMPDIR (or a full disk) stops the private python3 link: infrastructure, not a check.
        self.git("update-ref", "refs/remotes/origin/main", self.first)
        report = self.tmp / "report.json"
        for mac in (False, True):
            with self.subTest(mac=mac):
                report.write_text("stale")
                code, out, seen = self.run_check("--report", str(report), mac=mac, tmpdir=str(self.tmp / "no-such/x"))
                self.assertEqual((code, seen), (2, None), out)
                self.assertIn("cannot create a temporary folder", out)
                document = json.loads(report.read_text())
                self.assertEqual({k: document[k] for k in ("head", "status", "exit_code", "failures")},
                                 {"head": self.second, "status": "setup_failure", "exit_code": 2,
                                  "failures": {"check": 0, "setup": 1}})
                self.assertIn("cannot create a temporary folder", document["steps"][0]["message"])
        # Without --report the code is the same.
        code, out, _ = self.run_check(tmpdir=str(self.tmp / "no-such/x"))
        self.assertEqual(code, 2, out)

    def test_setup_failures_before_check_py_write_a_report(self):
        report = self.tmp / "report.json"
        # No remote main: HEAD is already resolved, so the report names it.
        code, out, seen = self.run_check("--report", str(report))
        self.assertEqual((code, seen), (2, None), out)
        document = json.loads(report.read_text())
        self.assertEqual({k: document[k] for k in ("head", "status", "exit_code", "failures")},
                         {"head": self.second, "status": "setup_failure", "exit_code": 2,
                          "failures": {"check": 0, "setup": 1}})
        (step,) = document["steps"]
        self.assertEqual((step["result"], step["failure"]), ("failed", "setup"))
        self.assertIn("no refs/remotes/origin/main", step["message"])
        # A message with quotes, backslashes and a newline stays valid JSON.
        code, out, _ = self.run_check("--report", str(report), base='a"b\\c\nd')
        self.assertEqual(code, 2, out)
        self.assertIn("TASK_CHECK_BASE must be", json.loads(report.read_text())["steps"][0]["message"])
        # An unwritable report: still exit 2, and the reason is printed.
        missing = self.tmp / "no-such-folder/report.json"
        code, out, _ = self.run_check("--report", str(missing))
        self.assertEqual(code, 2, out)
        self.assertIn("cannot write the report", out)


if __name__ == "__main__":
    unittest.main()
