"""Tests for CI resilience guardrails (checkout hang bounds, cargo-audit retry, graph checks)."""

from __future__ import annotations

import os
import re
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent.parent
WORKFLOWS = ROOT / ".github" / "workflows"


def load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text())


class CiResilienceTests(unittest.TestCase):
    def test_gate_and_plan_checkouts_bound_hangs_and_retry_on_timeout(self):
        ci = load("ci.yml")
        for job_id, prefix in (("plan", "plan_checkout"), ("verdict", "verdict_checkout"), ("required", "required_checkout")):
            job = ci["jobs"][job_id]
            job_timeout = job.get("timeout-minutes")
            self.assertIsNotNone(job_timeout, f"{job_id} must set timeout-minutes")
            self.assertGreaterEqual(job_timeout, 8, f"{job_id} needs room for 3 bounded checkout attempts + waits")

            steps_by_id = {step["id"]: step for step in job["steps"] if "id" in step}
            for attempt in (1, 2, 3):
                step_id = f"{prefix}_{attempt}"
                self.assertIn(step_id, steps_by_id, f"{job_id} missing {step_id}")
                step = steps_by_id[step_id]
                step_timeout = step.get("timeout-minutes")
                self.assertIsNotNone(step_timeout, f"{job_id}.{step_id} must set step timeout-minutes")
                self.assertLessEqual(step_timeout, 2, f"{job_id}.{step_id} timeout must be <= 2m so hangs retry")
                if attempt < 3:
                    self.assertTrue(step.get("continue-on-error"), f"{job_id}.{step_id} must set continue-on-error: true")
                else:
                    self.assertFalse(step.get("continue-on-error", False), f"{job_id}.{step_id} must fail closed")

            for idx, step in enumerate(job["steps"]):
                cond = step.get("if", "")
                if f"{prefix}_1.outcome" in cond or f"{prefix}_2.outcome" in cond:
                    self.assertIn("== 'failure'", cond, f"{job_id} step {idx} must retry on failure")
                    self.assertIn("== 'cancelled'", cond, f"{job_id} step {idx} must retry on timeout/cancelled")
                    self.assertNotIn("!= 'success'", cond, f"{job_id} step {idx} must not fire when previous attempt was skipped")

    def test_rust_audit_retries_advisory_db_clone_and_runs_no_fetch(self):
        ci = load("ci.yml")
        step = next(
            s for s in ci["jobs"]["rust-clippy"]["steps"]
            if s.get("name") == "Audit locked dependencies"
        )
        script = step["run"]

        def run_audit(fail_first: int):
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                bin_dir = tmp_path / "bin"
                bin_dir.mkdir()
                runner_temp = tmp_path / "runner_temp"
                runner_temp.mkdir()
                log = tmp_path / "log.txt"
                attempts = tmp_path / "attempts.txt"
                attempts.write_text("0\n")

                def write_stub(name: str, body: str):
                    path = bin_dir / name
                    path.write_text("#!/bin/sh\n" + body)
                    path.chmod(0o755)

                write_stub("timeout", 'shift\nexec "$@"\n')
                write_stub("sleep", f'echo "sleep $*" >> "{log}"\n')
                write_stub("rustc", 'echo "rustc 1.100.1 (stub)"\n')
                write_stub(
                    "git",
                    f'n=$(cat "{attempts}")\n'
                    f'n=$((n + 1))\n'
                    f'echo "$n" > "{attempts}"\n'
                    f'echo "git $*" >> "{log}"\n'
                    f'if [ "$n" -le {fail_first} ]; then exit 128; fi\n'
                    f'dest=""\n'
                    f'for arg in "$@"; do dest="$arg"; done\n'
                    f'mkdir -p "$dest"\n',
                )
                write_stub(
                    "cargo",
                    f'echo "cargo $*" >> "{log}"\n'
                    f'if [ "$1" = "tree" ]; then echo "curve25519-dalek v4.1.3"; fi\n',
                )
                done = subprocess.run(
                    ["bash", "-e", "-c", script],
                    cwd=tmp_path,
                    capture_output=True,
                    text=True,
                    env={"PATH": f"{bin_dir}:{os.environ['PATH']}", "RUNNER_TEMP": str(runner_temp)},
                )
                calls = log.read_text().splitlines() if log.exists() else []
                return done.returncode, calls, done.stdout + done.stderr, str(runner_temp)

        rc, calls, out, runner_temp = run_audit(fail_first=1)
        self.assertEqual(rc, 0, out)
        self.assertEqual([c for c in calls if c.startswith("sleep ")], ["sleep 10"])
        self.assertEqual(len([c for c in calls if c.startswith("git ")]), 2)
        self.assertEqual(
            [c for c in calls if c.startswith("cargo audit ")],
            [f"cargo audit --db {runner_temp}/rustsec-advisory-db --no-fetch --ignore RUSTSEC-2026-0620"],
        )

        rc, calls, out, _ = run_audit(fail_first=3)
        self.assertNotEqual(rc, 0)
        self.assertEqual([c for c in calls if c.startswith("sleep ")], ["sleep 10", "sleep 20"])
        self.assertEqual(len([c for c in calls if c.startswith("git ")]), 3)
        self.assertEqual([c for c in calls if c.startswith("cargo audit ")], [])
        self.assertIn("Failed to clone RustSec/advisory-db.git after 3 attempts", out)

    def test_ios_checks_outlast_a_short_registry_outage(self):
        ios = load("conn-ios-checks.yml")
        self.assertEqual(ios["env"]["CARGO_NET_RETRY"], "10")
        for job_id, job in ios["jobs"].items():
            for scope in (job, *job["steps"]):
                self.assertNotIn("CARGO_NET_RETRY", scope.get("env", {}), job_id)

    def test_conn_checks_bounds_hub_api_timeout_and_runs_real_graph_tests(self):
        conn_checks = load("conn-checks.yml")
        api = conn_checks["jobs"]["api"]
        self.assertLessEqual(api["timeout-minutes"], 25, "Hub API hang must not freeze merge queue for 60m")

        contracts = conn_checks["jobs"]["contracts"]
        step = next(
            (s for s in contracts["steps"] if s.get("name") == "Release selection and Apple signing graph tests"),
            None,
        )
        self.assertIsNotNone(step, "contracts job must run real release-selection & Apple signing graph tests")
        run = step["run"]
        self.assertIn("ORBIT_TEST_RELEASE_GRAPH=1", run)
        self.assertIn("test_release_selection.py", run)
        self.assertIn("test_apple_signing_plan.py", run)

    def test_a_failed_or_slow_retention_pass_is_no_red_check(self):
        workflow = load("prune-main-builds.yml")
        self.assertEqual(workflow["permissions"], {})
        self.assertEqual(workflow["concurrency"], {"group": "prune-main-builds", "cancel-in-progress": False})
        (job,) = workflow["jobs"].values()
        self.assertEqual((job["permissions"], job["continue-on-error"]), ({"contents": "write"}, True))
        checkout, prune = job["steps"]
        for step in (checkout, prune):
            # On the job alone GitHub still shows a failed check on main's commit.
            self.assertIs(step["continue-on-error"], True)
        self.assertLess(prune["timeout-minutes"], job["timeout-minutes"])
        # A write token runs main's code only, and event text reaches the script as data.
        self.assertEqual(checkout["with"], {"persist-credentials": False})
        self.assertEqual(prune["env"]["PUBLISHED"], "${{ github.event.workflow_run.head_sha }}")
        self.assertEqual(prune["run"], 'python3 tools/ci-plan/github.py prune "$PUBLISHED"')

    def image_cargo(self, folder, *command):
        return subprocess.run([str(ROOT / "tools/ci-plan/image-cargo.sh"), *command], capture_output=True, text=True,
                              env={"PATH": os.environ["PATH"], "RUNNER_TEMP": folder, "LOG": f"{folder}/log"})

    def test_a_planner_that_fails_with_the_image_cargo_runs_again_with_the_pins(self):
        planner = 'echo "${RUSTUP_TOOLCHAIN:-pins} $RUSTUP_AUTO_INSTALL" >> "$LOG"; echo "by=${RUSTUP_TOOLCHAIN:-pins}"; '
        only_pins = planner + '[ -z "${RUSTUP_TOOLCHAIN:-}" ]'
        for label, script, code, output, attempts in (
            ("the image's Cargo serves", planner, 0, "by=stable\n", ["stable 0"]),
            ("only the pins serve", only_pins, 0, "by=pins\n", ["stable 0", "pins 1"]),
            ("neither serves", planner + "exit 7", 7, "", ["stable 0", "pins 1"]),
        ):
            with self.subTest(label), tempfile.TemporaryDirectory() as folder:
                done = self.image_cargo(folder, "sh", "-c", script)
                # Nothing of a failed attempt reaches GITHUB_OUTPUT.
                self.assertEqual((done.returncode, done.stdout), (code, output), done.stderr)
                self.assertEqual(Path(folder, "log").read_text().splitlines(), attempts)
                self.assertEqual("::notice::" in done.stderr, len(attempts) == 2)
                self.assertEqual(list(Path(folder).glob("image-cargo.*")), [])
                # The job's next planner starts with whichever one served.
                Path(folder, "log").unlink()
                self.assertEqual(self.image_cargo(folder, "sh", "-c", planner).returncode, 0)
                self.assertEqual(Path(folder, "log").read_text().splitlines(), [attempts[-1]])

    def lanes(self, script, parallel):
        with tempfile.TemporaryDirectory() as folder:
            return subprocess.run(
                ["bash", "-c", "set -euo pipefail\n. contracts/check-hub-lib.sh\nwork=$1\ntrap stop_lanes EXIT\n"
                 + script.replace("RUN", f'run_lanes {parallel} "$work"'), "lanes", folder],
                cwd=ROOT, capture_output=True, text=True, timeout=30)

    def test_hub_api_lanes_overlap_and_print_in_order(self):
        # Each lane waits for the other's file, so they pass only side by side.
        script = """
        meet() { touch "$work/$1"; for _ in $(seq 100); do [ ! -e "$work/$2" ] || return 0; sleep 0.05; done; return 1; }
        one() { meet a b; sleep 0.2; echo first; }
        two() { meet b a; echo second; }
        RUN one two; echo after"""
        done = self.lanes(script, 1)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertLess(done.stdout.index("first"), done.stdout.index("second"))
        self.assertIn("after", done.stdout)

    def test_a_failed_hub_api_lane_fails_the_script_with_its_output(self):
        # `false` ends its lane under `set -e`, and the other lanes still run to their end.
        script = """
        good() { echo good ran; }
        bad() { echo bad says why; false; echo never; }
        worse() { fail "worse refused"; }
        RUN bad good worse; echo after"""
        for parallel in (0, 1):
            with self.subTest(parallel=parallel):
                done = self.lanes(script, parallel)
                self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
                for line in ("bad says why", "good ran", "worse refused", "== FAILED bad (exit 1)", "== FAILED worse (exit 1)"):
                    self.assertIn(line, done.stdout)
                self.assertNotIn("never", done.stdout)
                self.assertNotIn("after", done.stdout)
                self.assertIn("failed: bad worse", done.stderr)

    def test_an_interrupted_script_stops_its_lanes(self):
        script = """
        long() { sleep 300 & echo $! > "$work/child"; wait; }
        stop() { while [ ! -s "$work/child" ]; do sleep 0.05; done; kill -TERM $$; }
        trap 'cat "$work/child" >&2; exit 143' TERM
        RUN long stop"""
        done = self.lanes(script, 1)
        self.assertEqual(done.returncode, 143, done.stdout + done.stderr)
        child = Path("/proc") / done.stderr.split()[0] / "stat"
        for _ in range(100):
            # Gone, or a zombie that nothing has reaped yet. It can go at any moment, so only the read itself can
            # tell: the open fails once it is gone, the read when it goes in between.
            try:
                state = child.read_text().rsplit(")", 1)[1].split()[0]
            except (FileNotFoundError, ProcessLookupError):
                break
            if state == "Z":
                break
            time.sleep(0.05)
        else:
            self.fail("the lane's child outlived the script")

    def test_hub_api_lanes_build_in_folders_of_their_own(self):
        script = (ROOT / "contracts/check-hub-api.sh").read_text()
        bodies = dict(re.findall(r"^(lane_\w+)\(\) \{\n(.*?)^\}", script, re.M | re.S))
        run = re.search(r'^run_lanes "\$parallel" "\$work" (.*)$', script, re.M)[1].split()
        self.assertEqual(sorted(run), sorted(bodies))
        targets = {name: tuple(sorted(set(re.findall(r'"\$(\w*target)"', body)))) for name, body in bodies.items()}
        self.assertEqual(targets, {
            "lane_hub_core": (),  # Orbit's own target/, as step 1, which has ended
            "lane_shared_operations": ("contracts_target",), "lane_conn_hub_api": ("target",),
            "lane_conn_orbit": ("conn_target",), "lane_ios_mock": ()})
        self.assertNotIn("cargo", bodies["lane_ios_mock"])


if __name__ == "__main__":
    unittest.main()
