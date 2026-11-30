"""The scheduler timer moves stop-then-start into the live release container, with the real release commands. Each
handover ends by starting one run in the new live; that run's minute claim (gateway_scheduler_claim_test.py) makes it
a no-op when the minute already ran."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import HORIZON, OPERATION, GatewayReleaseFixture

TIMER = "orbit-gateway-scheduler.timer"
RUN = "orbit-gateway-scheduler.service"
LEGACY = "orbit-process-7-schedule-work.service"
CUSTOM = "orbit-custom-scheduler.service"
ABSOLUTE = "{ path=/usr/bin/php8.5 ; argv[]=/usr/bin/php8.5 -d memory_limit=-1 /home/orbit/orbit/apps/gateway/artisan schedule:work ; }"

# The minute guard reads the second; the fixture's minute is always in its middle.
CLOCK = """#!/bin/sh
if [ "$1" = "-u" ] && [ "$2" = "+%S" ]; then echo 30; exit 0; fi
exec /bin/date "$@"
"""


class SchedulerFixture(GatewayReleaseFixture):
    def setUp(self):
        super().setUp()
        (self.stubs / "date").write_text(CLOCK)
        (self.stubs / "date").chmod(0o755)

    def legacy_former(self):
        """Today's Node 14: the former live predates the timer and runs the Gateway Process schedule-work."""
        self.serving_former()
        (self.state / f"{self.retained}-{TIMER}.unit").unlink()
        self.scheduling(self.retained, LEGACY)
        (self.state / f"{self.retained}-schedule-work-process").touch()

    def custom_worker(self, *machines):
        """A schedule:work under a name no rule knows, with an absolute artisan path from another directory."""
        for machine in machines:
            (self.state / f"{machine}-{CUSTOM}.unit").touch()
            (self.state / f"{machine}-{CUSTOM}.execstart").write_text(ABSOLUTE)

    def scheduling(self, machine, unit=TIMER):
        (self.state / f"{machine}-{unit}").touch()
        (self.state / f"{machine}-{unit}.enabled").touch()

    def running(self, machine, unit=TIMER):
        return (self.state / f"{machine}-{unit}").exists()

    def enabled(self, machine, unit=TIMER):
        return (self.state / f"{machine}-{unit}.enabled").exists()

    def events(self):
        return (self.state / "events").read_text().splitlines()

    def scheduler_events(self):
        return [line for line in self.events()
                if line.startswith("run ends") or any(line.endswith(" " + unit) for unit in (TIMER, RUN, LEGACY, CUSTOM))]

    def release(self):
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        return self.run_script(self.phase, "retire", self.sha, OPERATION)

    def assert_one_scheduler_in_live(self):
        # Exactly one scheduler: the timer in the new live, enabled; nothing schedules in the former live, and no
        # schedule:work runs beside the timer.
        self.assertTrue(self.running(self.candidate) and self.enabled(self.candidate))
        for unit in (TIMER, RUN, LEGACY, CUSTOM):
            self.assertFalse(self.running(self.retained, unit), unit)
            self.assertFalse(self.enabled(self.retained, unit), unit)
        for unit in (LEGACY, CUSTOM):
            self.assertFalse(self.running(self.candidate, unit) or self.enabled(self.candidate, unit), unit)
        self.assertFalse((self.state / f"{self.retained}-schedule-work-process").exists())


class GatewayReleaseScheduler(SchedulerFixture):
    def test_a_forward_release_stops_the_former_timer_then_starts_the_candidate_and_its_minute(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.assert_ok(self.release())
        # The candidate's run starts once after its timer: its claim runs the minute only if neither side ran it.
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}",
                                                   f"start {self.candidate} {RUN}"])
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
                                                   f"start {self.candidate} {TIMER}", f"start {self.candidate} {RUN}"])
        self.assertIn(f"wait run {self.retained} --pid=4242", self.events())
        self.assert_one_scheduler_in_live()

    def test_a_run_that_outlasts_the_bound_is_stopped_before_the_candidate_timer_starts(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"{self.retained}-{RUN}").touch()
        (self.state / f"{self.retained}-{RUN}.pid").write_text("4242")
        self.assert_ok(self.release())
        self.assertIn(f"wait run {self.retained} --pid=4242", self.events())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"stop {self.retained} {RUN}",
                                                   f"start {self.candidate} {TIMER}", f"start {self.candidate} {RUN}"])
        self.assert_one_scheduler_in_live()

    def test_a_rejected_catch_up_fails_quiesce_and_retire_and_keeps_the_handover_open(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"broken-start-{RUN}").touch()
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        for phase in ("quiesce", "retire"):
            result = self.run_script(self.phase, phase, self.sha, OPERATION)
            self.assertNotEqual(result.returncode, 0, phase)
            self.assertIn("the scheduler's run did not start", result.stderr)
            self.assertTrue((self.journal / "operation").exists(), phase)
        # Fixed, --recover finishes the handover.
        (self.state / f"broken-start-{RUN}").unlink()
        self.assert_ok(self.run_script(self.phase, "recover", self.sha, OPERATION))
        self.assert_one_scheduler_in_live()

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
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}",
                                                   f"start {self.candidate} {RUN}"])
        self.assert_one_scheduler_in_live()
        self.assertEqual(json.loads(self.inventory.read_text())["old"], self.old)

    def test_recover_completes_an_interrupted_scheduler_handover_with_one_scheduler(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.assert_ok(self.switch())
        self.assertTrue(self.running(self.retained))
        self.assert_ok(self.run_script(self.phase, "recover", self.sha, OPERATION))
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"start {self.candidate} {TIMER}",
                                                   f"start {self.candidate} {RUN}"])
        self.assert_one_scheduler_in_live()


if __name__ == "__main__":
    unittest.main()
