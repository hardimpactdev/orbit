"""Tests for CI resilience guardrails (checkout hang bounds, cargo-audit retry, graph checks)."""

from __future__ import annotations

import os
import subprocess
import tempfile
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


if __name__ == "__main__":
    unittest.main()
