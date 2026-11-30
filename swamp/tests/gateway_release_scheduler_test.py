"""The scheduler timer moves stop-then-start into the live release container, with the real release commands."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import HORIZON, OPERATION, GatewayReleaseFixture

TIMER = "orbit-gateway-scheduler.timer"
RUN = "orbit-gateway-scheduler.service"
LEGACY = "orbit-process-7-schedule-work.service"


CLOCK = """#!/bin/sh
f="$FIXTURE_ROOT/state/clock"
if [ "$1" = "+%s" ] && [ -s "$f" ]; then
  head -n 1 "$f"
  tail -n +2 "$f" > "$f.next"
  if [ -s "$f.next" ]; then mv "$f.next" "$f"; else rm -f "$f" "$f.next"; fi
  exit 0
fi
if [ "$1" = "-u" ] && [ "$2" = "+%S" ]; then echo 30; exit 0; fi
exec /bin/date "$@"
"""


class SchedulerFixture(GatewayReleaseFixture):
    def setUp(self):
        super().setUp()
        # The minute the former scheduler stopped in, then the minute the candidate's timer starts in.
        (self.stubs / "date").write_text(CLOCK)
        (self.stubs / "date").chmod(0o755)
        self.clock(600_030, 600_035)

    def clock(self, *seconds):
        (self.state / "clock").write_text("".join(f"{second}\n" for second in seconds))

    def legacy_former(self):
        """Today's Node 14: the former live predates the timer and runs the Gateway Process schedule-work."""
        self.serving_former()
        (self.state / f"{self.retained}-{TIMER}.unit").unlink()
        self.scheduling(self.retained, LEGACY)
        (self.state / f"{self.retained}-schedule-work-process").touch()

    def scheduling(self, machine, unit=TIMER):
        (self.state / f"{machine}-{unit}").touch()
        (self.state / f"{machine}-{unit}.enabled").touch()

    def running(self, machine, unit=TIMER):
        return (self.state / f"{machine}-{unit}").exists()

    def enabled(self, machine, unit=TIMER):
        return (self.state / f"{machine}-{unit}.enabled").exists()

    def scheduler_events(self):
        return [line for line in (self.state / "events").read_text().splitlines()
                if line.startswith("run ends") or any(line.endswith(" " + unit) for unit in (TIMER, RUN, LEGACY))]

    def release(self):
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        return self.run_script(self.phase, "retire", self.sha, OPERATION)

    def assert_one_scheduler_in_live(self):
        # Exactly one scheduler: the timer in the new live, enabled; nothing schedules in the former live.
        self.assertTrue(self.running(self.candidate) and self.enabled(self.candidate))
        for unit in (TIMER, RUN, LEGACY):
            self.assertFalse(self.running(self.retained, unit), unit)
            self.assertFalse(self.enabled(self.retained, unit), unit)


class GatewayReleaseScheduler(SchedulerFixture):
    def test_a_forward_release_stops_the_former_timer_before_starting_the_candidate(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}"])
        self.assert_one_scheduler_in_live()
        self.assertIn(TIMER, (self.journal / "background").read_text().splitlines())

    def test_a_run_still_going_at_the_handover_finishes_before_the_candidate_timer_starts(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"{self.retained}-{RUN}").touch()
        (self.state / f"{self.retained}-{RUN}.pid").write_text("4242")
        (self.state / f"{self.retained}-{RUN}.ends").touch()
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"run ends {self.retained}",
                                                   f"start {self.candidate} {TIMER}"])
        self.assertIn(f"wait run {self.retained} --pid=4242", (self.state / "events").read_text().splitlines())
        self.assert_one_scheduler_in_live()

    def test_a_run_that_outlasts_the_bound_is_stopped_before_the_candidate_timer_starts(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"{self.retained}-{RUN}").touch()
        (self.state / f"{self.retained}-{RUN}.pid").write_text("4242")
        self.assert_ok(self.release())
        self.assertIn(f"wait run {self.retained} --pid=4242", (self.state / "events").read_text().splitlines())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"stop {self.retained} {RUN}",
                                                   f"start {self.candidate} {TIMER}"])
        self.assert_one_scheduler_in_live()

    def test_a_handover_that_crosses_a_minute_runs_that_minute_once_in_the_candidate(self):
        self.serving_former()
        self.scheduling(self.retained)
        # The former stopped in minute 10000; the wait for its run ended in minute 10001, after that minute's tick.
        self.clock(600_030, 600_062)
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}",
                                                   f"start {self.candidate} {RUN}"])
        self.assert_one_scheduler_in_live()

    def test_a_handover_within_one_minute_starts_no_extra_run(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.clock(600_030, 600_059)
        self.assert_ok(self.release())
        self.assertNotIn(f"start {self.candidate} {RUN}", self.scheduler_events())

    def test_a_timer_whose_unit_file_is_gone_still_stops_before_the_candidate_starts(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"fragment-removed-{self.retained}").touch()
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events()[0], f"stop {self.retained} {TIMER}")
        self.assertFalse(self.running(self.retained))

    def test_a_former_live_kept_as_old_has_its_timer_not_enabled(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.assert_ok(self.release())
        self.assert_parked("former", self.old)
        self.assertFalse(self.enabled(self.retained))
        self.assertEqual(json.loads(self.inventory.read_text())["old"], self.old)

    def test_a_rollback_between_timer_releases_hands_the_timer_over_and_the_old_one_ticks_again(self):
        # The target is the stopped old a timer release left: its timer installed and disabled.
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"{self.candidate}-{TIMER}.unit").touch()
        self.inventory.write_text(json.dumps({**json.loads(self.inventory.read_text()), "old": self.sha,
                                              "verified": [self.old, self.sha]}))
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}"])
        self.assert_one_scheduler_in_live()
        self.assertEqual(json.loads(self.inventory.read_text())["old"], self.old)

    def test_recover_completes_an_interrupted_scheduler_handover_with_one_scheduler(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.assert_ok(self.switch())
        self.assertTrue(self.running(self.retained))
        self.assert_ok(self.run_script(self.phase, "recover", self.sha, OPERATION))
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}"])
        self.assert_one_scheduler_in_live()


if __name__ == "__main__":
    unittest.main()
