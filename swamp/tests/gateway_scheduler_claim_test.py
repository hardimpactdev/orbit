"""The Gateway scheduler run's minute claim, run as it ships: one schedule:run per UTC minute across every release
container, whichever timer, catch-up or replayed phase starts it."""
import os
import subprocess
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

CLAIM = Path(__file__).resolve().parents[1] / "ansible/files/gateway-web/orbit-gateway-scheduler-claim"


class SchedulerClaim(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.home = self.root / "orbit-home"
        self.home.mkdir()
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        # The clock: `date -u +%Y%m%d%H%M%S` answers the time this test sets.
        (bin_dir / "date").write_text('#!/bin/sh\ncat "$CLAIM_NOW"\n')
        (bin_dir / "date").chmod(0o755)
        self.now = self.root / "now"
        self.env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}", "ORBIT_HOME": str(self.home),
                    "CLAIM_NOW": str(self.now)}

    def claim(self, now):
        return self.claim_mode(None, now)

    def claim_mode(self, mode, now):
        self.now.write_text(now + "\n")
        return subprocess.run([str(CLAIM), *([mode] if mode else [])], env=self.env, check=False, timeout=10).returncode

    def test_a_minute_runs_once_whoever_starts_its_run(self):
        # The former live's timer ticks minute M at :00; a delayed handover's catch-up in the candidate is in M too.
        self.assertEqual(self.claim("20261130120000"), 0)
        self.assertEqual(self.claim("20261130120031"), 1)
        # A replayed retire or --recover starts the run again in the same minute: still skipped.
        self.assertEqual(self.claim("20261130120045"), 1)
        self.assertEqual((self.home / "gateway-scheduler.minute").read_text(), "202611301200\n")

    def test_a_minute_nobody_ran_runs_on_the_catch_up(self):
        # The former ran M-1; the candidate's timer started after M's tick, so only the catch-up can run M.
        self.assertEqual(self.claim("20261130115900"), 0)
        self.assertEqual(self.claim("20261130120007"), 0)
        self.assertEqual(self.claim("20261130120100"), 0)

    def test_the_last_two_seconds_of_a_minute_claim_nothing(self):
        # schedule:run would start in the next minute: the run is skipped and that minute stays free for its tick.
        self.assertEqual(self.claim("20261130120058"), 1)
        self.assertFalse((self.home / "gateway-scheduler.minute").read_text().strip())
        self.assertEqual(self.claim("20261130120100"), 0)

    def test_an_earlier_minute_never_runs_after_a_later_one(self):
        self.assertEqual(self.claim("20261130120500"), 0)
        self.assertEqual(self.claim("20261130120400"), 1)

    def test_an_unreadable_claim_fails_the_run_instead_of_skipping_it(self):
        self.home.chmod(0o500)
        self.addCleanup(self.home.chmod, 0o700)
        if os.geteuid() == 0:
            self.skipTest("root writes everywhere")
        self.assertEqual(self.claim("20261130120000"), 255)

    def test_check_proves_the_claim_works_and_claims_nothing(self):
        self.assertEqual(self.claim_mode("check", "20261130120000"), 0)
        self.assertEqual(self.claim("20261130120000"), 0)
        (self.home / "gateway-scheduler.minute").chmod(0o444)
        self.addCleanup((self.home / "gateway-scheduler.minute").chmod, 0o644)
        if os.geteuid() != 0:
            self.assertEqual(self.claim_mode("check", "20261130120100"), 255)

    def test_record_claims_the_minute_a_schedule_work_stopped_in(self):
        # Also in a minute's last 2 s, and again without harm.
        self.assertEqual(self.claim_mode("record", "20261130141059"), 0)
        self.assertEqual(self.claim_mode("record", "20261130141059"), 0)
        self.assertEqual(self.claim("20261130141030"), 1)
        self.assertEqual(self.claim("20261130141102"), 0)

    def test_racing_runs_of_one_minute_run_once(self):
        self.now.write_text("20261130120000\n")
        with ThreadPoolExecutor(max_workers=16) as pool:
            codes = list(pool.map(lambda _: subprocess.run([str(CLAIM)], env=self.env, check=False, timeout=10).returncode,
                                  range(32)))
        self.assertEqual(sorted(codes), [0] + [1] * 31)


if __name__ == "__main__":
    unittest.main()
