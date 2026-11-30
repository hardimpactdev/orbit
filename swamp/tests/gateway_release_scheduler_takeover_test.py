"""The first timer release takes the scheduler over from schedule:work, and a candidate timer that does not start hands it
back; with the real release commands."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import OPERATION
from gateway_release_scheduler_test import LEGACY, TIMER, SchedulerFixture


class GatewayReleaseSchedulerTakeover(SchedulerFixture):
    def test_the_first_release_with_the_timer_takes_over_from_schedule_work(self):
        self.legacy_former()
        self.inventory.write_text(json.dumps({**json.loads(self.inventory.read_text()), "verified": [self.old]}))
        self.assert_ok(self.release())
        # The former timer's stop finds no unit; the schedule:work unit stops, confirmed, and its process is gone first.
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"stop {self.retained} {LEGACY}",
                                                   f"start {self.candidate} {TIMER}"])
        self.assertFalse((self.state / f"{self.retained}-schedule-work-process").exists())
        self.assertFalse(self.running(self.candidate, LEGACY))
        self.assert_one_scheduler_in_live()
        # No release that still runs schedule:work stays to roll back to: the takeover keeps no old.
        self.assertIn("delete former", (self.state / "events").read_text())
        self.assertFalse((self.state / "former").exists())
        self.assertIsNone(json.loads(self.inventory.read_text())["old"])

    def test_a_schedule_work_unit_restarting_during_discovery_is_found_by_what_it_runs(self):
        # Between two restarts the unit is not active, so no list of active units names it; its process comes back.
        self.legacy_former()
        (self.state / f"{self.retained}-{LEGACY}").unlink()
        (self.state / f"{self.retained}-{LEGACY}.unit").touch()
        self.assert_ok(self.release())
        self.assertIn(f"stop {self.retained} {LEGACY}", self.scheduler_events())
        self.assertFalse(self.enabled(self.retained, LEGACY))
        self.assertFalse((self.state / f"{self.retained}-schedule-work-process").exists())
        self.assert_one_scheduler_in_live()

    def test_a_schedule_work_with_an_absolute_artisan_path_from_another_directory_stops_too(self):
        self.legacy_former()
        for name in (LEGACY, f"{LEGACY}.enabled"):
            (self.state / f"{self.retained}-{name}").unlink()
        custom = "gateway-cron.service"
        self.scheduling(self.retained, custom)
        (self.state / f"{self.retained}-{custom}.execstart").write_text(
            "{ path=/usr/bin/php8.5 ; argv[]=/usr/bin/php8.5 -d memory_limit=-1 /home/orbit/orbit/apps/gateway/artisan schedule:work ; }")
        self.assert_ok(self.release())
        self.assertFalse(self.running(self.retained, custom) or self.enabled(self.retained, custom))
        self.assertFalse((self.state / f"{self.retained}-schedule-work-process").exists())
        self.assert_one_scheduler_in_live()

    def test_a_failed_unit_listing_or_a_remaining_process_fails_before_the_candidate_timer_starts(self):
        for broken in ("broken-unit-list-{}", "broken-pgrep-{}", None):
            with self.subTest(broken=broken):
                self.setUp()
                self.legacy_former()
                if broken:
                    (self.state / broken.format(self.retained)).touch()
                else:
                    # A schedule:work that no unit runs: started by hand, it survives every unit stop.
                    (self.state / f"{self.retained}-{LEGACY}").unlink()
                    (self.state / f"{self.retained}-{LEGACY}.enabled").unlink()
                result = self.release()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("schedule:work", result.stderr)
                self.assertFalse(self.running(self.candidate))
                self.assertTrue((self.journal / "operation").exists())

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
        self.legacy_former()
        (self.state / f"{self.retained}-{LEGACY}.unit").touch()
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.retained} schedules again", result.stderr)
        self.assertTrue(self.running(self.retained, LEGACY) and self.enabled(self.retained, LEGACY))
        self.assertFalse(self.running(self.candidate))
        self.assertFalse(self.running(self.retained))

    def test_a_hand_back_without_a_usable_owner_fails_and_says_none_schedules(self):
        # The former live's timer file is gone: nothing there can schedule again.
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"{self.retained}-{TIMER}.unit").unlink()
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot schedule again: no scheduler runs", result.stderr)
        self.assertFalse(self.running(self.retained) or self.running(self.candidate))

    def test_a_hand_back_to_a_former_host_owner_fails_and_says_none_schedules(self):
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.run_move()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("host cannot schedule again: no scheduler runs", result.stderr)
        self.assertFalse(self.running(self.candidate))


if __name__ == "__main__":
    unittest.main()
