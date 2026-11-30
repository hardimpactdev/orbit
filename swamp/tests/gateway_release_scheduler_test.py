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


class GatewayReleaseScheduler(GatewayReleaseFixture):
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

    def test_the_first_release_with_the_timer_takes_over_from_schedule_work(self):
        # Today's Node 14: the former live runs the Gateway Process schedule-work.
        self.serving_former()
        self.scheduling(self.retained, LEGACY)
        self.assert_ok(self.release())
        # The former live has no timer; its stop is a no-op. The schedule:work unit stops, confirmed, before the timer starts.
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"stop {self.retained} {LEGACY}",
                                                   f"start {self.candidate} {TIMER}"])
        self.assertFalse(self.running(self.candidate, LEGACY))
        self.assert_one_scheduler_in_live()

    def test_a_timer_whose_unit_file_is_gone_still_stops_before_the_candidate_starts(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"fragment-removed-{self.retained}").touch()
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events()[0], f"stop {self.retained} {TIMER}")
        self.assertFalse(self.running(self.retained))

    def test_a_candidate_timer_that_does_not_start_hands_the_scheduler_back_to_the_former_live(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"{self.retained}-{TIMER}.unit").touch()
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.retained} schedules again", result.stderr)
        # Exactly one scheduler: the former live's, enabled again; the candidate's is stopped and the handover stays open.
        self.assertTrue(self.running(self.retained) and self.enabled(self.retained))
        self.assertFalse(self.running(self.candidate) or self.enabled(self.candidate))
        self.assertTrue((self.journal / "operation").exists())
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"stop {self.candidate} {TIMER}",
                                                   f"start {self.retained} {TIMER}"])
        # Once the cause is fixed, --recover hands it over again.
        (self.state / f"broken-start-{TIMER}").unlink()
        self.assert_ok(self.run_script(self.phase, "recover", self.sha, OPERATION))
        self.assert_one_scheduler_in_live()

    def test_the_first_release_hands_schedule_work_back_when_the_candidate_timer_does_not_start(self):
        self.serving_former()
        self.scheduling(self.retained, LEGACY)
        (self.state / f"{self.retained}-{LEGACY}.unit").touch()
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.retained} schedules again", result.stderr)
        self.assertTrue(self.running(self.retained, LEGACY) and self.enabled(self.retained, LEGACY))
        self.assertFalse(self.running(self.candidate))
        self.assertFalse(self.running(self.retained))

    def test_a_former_live_kept_as_old_has_its_timer_not_enabled(self):
        self.serving_former()
        self.scheduling(self.retained)
        self.assert_ok(self.release())
        self.assert_parked("former", self.old)
        self.assertFalse(self.enabled(self.retained))
        self.assertEqual(json.loads(self.inventory.read_text())["old"], self.old)

    def test_a_rollback_target_that_kept_its_timer_enabled_starts_it_only_after_live_stopped(self):
        # A controller from before the timer left the old release with its timer enabled: its boot starts it.
        self.serving_former()
        self.scheduling(self.retained)
        self.scheduling(self.candidate)
        self.inventory.write_text(json.dumps({**json.loads(self.inventory.read_text()), "old": self.sha,
                                              "verified": [self.old, self.sha]}))
        (self.journal / "scheduler-unit").write_text(TIMER + "\n")
        # The rollback build's step, then the handover.
        self.assert_ok(self.run_script(self.mirror / "swamp/scripts/gateway-release-container.sh", "build", self.sha,
                                       OPERATION, "false", "{}", "true"))
        self.assertFalse(self.running(self.candidate))
        self.assertFalse(self.enabled(self.candidate))
        self.assert_ok(self.release())
        self.assertEqual(self.scheduler_events(), [f"stop {self.candidate} {TIMER}", f"stop {self.retained} {TIMER}",
                                                   f"start {self.candidate} {TIMER}"])
        self.assert_one_scheduler_in_live()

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
