"""The first timer release takes the scheduler over from schedule:work, found by what it runs, in a former live
container or on the host; a candidate timer that does not start hands it back. With the real release commands."""
import json
import os
import subprocess
import sys
import unittest
from datetime import datetime, timedelta
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import HORIZON, OPERATION
from gateway_release_scheduler_test import (
    ABSOLUTE,
    CUSTOM,
    LEGACY,
    RUN,
    TIMER,
    SchedulerFixture,
)


class GatewayReleaseSchedulerTakeover(SchedulerFixture):
    def gateway_app(self):
        """The host Gateway's artisan directory, as the controller names it in this fixture."""
        return str(self.home / "orbit/apps/gateway")

    def claim(self, now):
        """Run the shipped claim against the shared state at a given UTC time."""
        clock = self.root / "claim-clock"
        clock.mkdir(exist_ok=True)
        (clock / "date").write_text(f"#!/bin/sh\necho {now}\n")
        (clock / "date").chmod(0o755)
        script = self.checkout / "swamp/ansible/files/gateway-web/orbit-gateway-scheduler-claim"
        return subprocess.run([str(script)], env={**os.environ, "PATH": f"{clock}:{os.environ['PATH']}"},
                              check=False, timeout=10).returncode

    @staticmethod
    def next_minute(minute):
        return (datetime.strptime(minute, "%Y%m%d%H%M") + timedelta(minutes=1)).strftime("%Y%m%d%H%M")

    def test_the_first_release_with_the_timer_takes_over_from_schedule_work(self):
        self.legacy_former()
        self.inventory.write_text(json.dumps({**json.loads(self.inventory.read_text()), "verified": [self.old]}))
        self.assert_ok(self.release())
        # The former timer's stop finds no unit; the schedule:work unit stops, confirmed, and its process is gone first.
        self.assertEqual(self.scheduler_events(), [f"stop {self.retained} {TIMER}", f"stop {self.retained} {LEGACY}",
                                                   f"start {self.candidate} {TIMER}", f"start {self.candidate} {RUN}"])
        self.assert_one_scheduler_in_live()
        # No release that still runs schedule:work stays to roll back to: the takeover keeps no old.
        self.assertIn("delete former", self.events())
        self.assertFalse((self.state / "former").exists())
        self.assertIsNone(json.loads(self.inventory.read_text())["old"])

    def test_a_schedule_work_unit_restarting_during_discovery_is_found_by_what_it_runs(self):
        # Between two restarts the unit is not active, so no list of active units names it; its process comes back.
        self.legacy_former()
        (self.state / f"{self.retained}-{LEGACY}").unlink()
        (self.state / f"{self.retained}-{LEGACY}.unit").touch()
        self.assert_ok(self.release())
        self.assertIn(f"stop {self.retained} {LEGACY}", self.scheduler_events())
        self.assert_one_scheduler_in_live()

    def test_a_custom_named_schedule_work_unit_never_starts_in_the_candidate(self):
        # The candidate is a clone: it has the same unit file. Its name passes every name rule.
        self.legacy_former()
        self.custom_worker(self.retained, self.candidate)
        self.scheduling(self.retained, CUSTOM)
        self.assert_ok(self.release())
        self.assertIn(CUSTOM, (self.journal / "background").read_text().splitlines())
        self.assertNotIn(f"start {self.candidate} {CUSTOM}", self.events())
        self.assert_one_scheduler_in_live()

    def test_a_hand_back_with_a_custom_named_schedule_work_restores_what_ran_and_starts_none_in_the_candidate(self):
        self.legacy_former()
        self.custom_worker(self.retained, self.candidate)
        self.scheduling(self.retained, CUSTOM)
        (self.state / f"{self.retained}-{LEGACY}.unit").touch()
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.retained} schedules again", result.stderr)
        for unit in (LEGACY, CUSTOM):
            self.assertTrue(self.running(self.retained, unit) and self.enabled(self.retained, unit), unit)
            self.assertFalse(self.running(self.candidate, unit) or self.enabled(self.candidate, unit), unit)
        self.assertFalse(self.running(self.candidate))

    def test_a_failed_unit_listing_or_a_remaining_process_fails_before_the_candidate_timer_starts(self):
        for broken in ("broken-unit-list-{}", "broken-pgrep-{}", None):
            with self.subTest(broken=broken):
                self.setUp()
                self.legacy_former()
                if broken == "broken-unit-list-{}":
                    # The switch lists the owner's units first: a failed listing changes nothing.
                    (self.state / broken.format(self.retained)).touch()
                    result = self.switch()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse((self.journal / "operation").exists())
                    continue
                if broken:
                    (self.state / broken.format(self.retained)).touch()
                else:
                    # A timer release with a schedule:work that no unit runs: started by hand, it survives every unit stop.
                    (self.state / f"{self.retained}-{LEGACY}").unlink()
                    (self.state / f"{self.retained}-{LEGACY}.enabled").unlink()
                    (self.state / f"{self.retained}-{TIMER}.unit").touch()
                    self.scheduling(self.retained)
                result = self.release()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("schedule:work", result.stderr)
                self.assertFalse(self.running(self.candidate))
                self.assertTrue((self.journal / "operation").exists())

    def test_a_timer_that_is_masked_or_has_a_bad_setting_writes_no_takeover_and_deletes_nothing(self):
        for state in ("bad-setting", "masked"):
            with self.subTest(state=state):
                self.setUp()
                self.legacy_former()
                (self.state / f"{self.retained}-{TIMER}.unit").touch()
                (self.state / f"{self.retained}-{TIMER}.loadstate").write_text(state)
                before = self.inventory.read_text()
                result = self.switch()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"is {state}", result.stderr)
                self.assertFalse((self.journal / "scheduler-takeover").exists())
                self.assertFalse((self.journal / "operation").exists())
                self.assertEqual(self.inventory.read_text(), before)
                self.assertTrue((self.state / "former").exists())

    def test_a_former_live_with_neither_timer_nor_schedule_work_writes_no_takeover(self):
        self.serving_former()
        (self.state / f"{self.retained}-{TIMER}.unit").unlink()
        result = self.switch()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("neither the scheduler timer nor a running or enabled schedule:work unit", result.stderr)
        self.assertFalse((self.journal / "scheduler-takeover").exists())

    def test_the_move_stops_a_restarting_host_worker_and_one_with_an_absolute_path(self):
        for case in ("restarting", "absolute"):
            with self.subTest(case=case):
                self.setUp()
                if case == "restarting":
                    # The role's unit between two restarts: not active, its process back in a moment.
                    unit = "orbit-gateway-schedule.service"
                    (self.state / f"host-{unit}.unit").touch()
                    (self.state / f"host-{unit}.enabled").touch()
                    (self.state / f"host-{unit}.execstart").write_text(
                        f'{{ path=/usr/bin/php8.5 ; argv[]=/usr/bin/php8.5 "{self.gateway_app()}/artisan" "schedule:work" ; }}')
                else:
                    unit = "gateway-cron.service"
                    self.scheduling("host", unit)
                    (self.state / f"host-{unit}.execstart").write_text(ABSOLUTE.replace("/home/orbit/orbit/apps/gateway", self.gateway_app()))
                    (self.state / f"host-{unit}.wd").write_text("/srv")
                (self.state / "host-schedule-work-process").write_text(f"4242 /usr/bin/php8.5 {self.gateway_app()}/artisan schedule:work")
                # Another project's scheduler on the host is not the Gateway's: it stays.
                (self.state / "host-shop-scheduler.service").touch()
                (self.state / "host-shop-scheduler.service.execstart").write_text("php /srv/shop/artisan schedule:work")
                (self.state / "host-shop-scheduler.service.user").write_text("shop")
                self.assert_ok(self.run_move())
                self.assertFalse(self.running("host", unit) or self.enabled("host", unit))
                self.assertFalse((self.state / "host-schedule-work-process").exists())
                self.assertTrue((self.state / "host-shop-scheduler.service").exists())
                self.assertTrue(self.running(self.candidate) and self.enabled(self.candidate))

    def test_the_move_stops_the_gateway_worker_of_any_user_and_never_another_applications_scheduler(self):
        # Another application's scheduler, as the Gateway's own user, with its process.
        invoices = "invoices-scheduler.service"
        self.scheduling("host", invoices)
        (self.state / f"host-{invoices}.execstart").write_text("{ path=/usr/bin/php ; argv[]=/usr/bin/php /srv/invoices/artisan schedule:work ; }")
        (self.state / f"host-{invoices}.wd").write_text("/srv/invoices")
        (self.state / "host-schedule-work-process-invoices").write_text("4300 /usr/bin/php /srv/invoices/artisan schedule:work")
        # The Gateway's schedule-work Process unit, as another user, with a relative artisan from the Gateway's directory.
        self.scheduling("host", LEGACY)
        (self.state / f"host-{LEGACY}.user").write_text("www-data")
        (self.state / "host-schedule-work-process").write_text(f"4242 /usr/bin/php8.5 {self.gateway_app()}/artisan schedule:work")
        self.assert_ok(self.run_move())
        self.assertFalse(self.running("host", LEGACY) or self.enabled("host", LEGACY))
        self.assertFalse((self.state / "host-schedule-work-process").exists())
        self.assertTrue(self.running("host", invoices) and self.enabled("host", invoices))
        self.assertTrue((self.state / "host-schedule-work-process-invoices").exists())
        self.assertNotIn(f"stop host {invoices}", self.events())
        self.assertTrue(self.running(self.candidate) and self.enabled(self.candidate))

    def test_the_takeover_claims_the_minute_schedule_work_stopped_in(self):
        self.legacy_former()
        self.assert_ok(self.release())
        claimed = (self.home / ".orbit/gateway-scheduler.minute").read_text().strip()
        self.assertRegex(claimed, r"^[0-9]{12}$")
        # schedule:work dispatched that minute's callback already: the catch-up in the same minute skips it.
        self.assertEqual(self.claim(claimed + "22"), 1)
        # The minute rolled over before the catch-up: it runs the new minute.
        self.assertEqual(self.claim(self.next_minute(claimed) + "02"), 0)

    def test_a_claim_that_does_not_work_fails_the_handover_and_recover_finishes_it(self):
        self.serving_former()
        self.scheduling(self.retained)
        state = self.home / ".orbit/gateway-scheduler.minute"
        state.write_text("202611301409\n")
        state.chmod(0o444)
        self.addCleanup(state.chmod, 0o644)
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        result = self.run_script(self.phase, "retire", self.sha, OPERATION)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("minute claim does not work", result.stderr)
        self.assertTrue((self.journal / "operation").exists())
        self.assertFalse(self.running(self.candidate))
        state.chmod(0o644)
        self.assert_ok(self.run_script(self.phase, "recover", self.sha, OPERATION))
        self.assert_one_scheduler_in_live()

    def test_a_minute_already_claimed_passes_the_check(self):
        # An intentional same-minute skip is no fault: the check proves only that the claim works.
        self.serving_former()
        self.scheduling(self.retained)
        (self.home / ".orbit/gateway-scheduler.minute").write_text("999912312359\n")
        self.assert_ok(self.release())
        self.assertEqual(self.claim("20261130141022"), 1)
        self.assert_one_scheduler_in_live()

    def test_a_dormant_schedule_work_unit_beside_a_missing_timer_fragment_authorizes_no_takeover(self):
        # A timer release keeps an installed, disabled schedule:work unit; its timer fragment is missing.
        self.serving_former()
        (self.state / f"{self.retained}-{TIMER}.unit").unlink()
        (self.state / f"{self.retained}-{LEGACY}.unit").touch()
        self.inventory.write_text(json.dumps({**json.loads(self.inventory.read_text()), "old": "e" * 40,
                                              "verified": [self.old, "e" * 40]}))
        before = self.inventory.read_text()
        result = self.switch()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("neither the scheduler timer nor a running or enabled schedule:work unit", result.stderr)
        self.assertFalse((self.journal / "scheduler-takeover").exists())
        self.assertFalse((self.journal / "operation").exists())
        self.assertEqual(self.inventory.read_text(), before)
        self.assertTrue((self.state / "former").exists())

    def test_a_candidate_timer_that_does_not_start_hands_the_scheduler_back_to_the_former_live(self):
        self.serving_former()
        self.scheduling(self.retained)
        (self.state / f"broken-start-{TIMER}").touch()
        result = self.release()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.retained} schedules again", result.stderr)
        # Exactly one scheduler: the former live's, enabled again; the candidate's is stopped and the handover stays open.
        self.assertTrue(self.running(self.retained) and self.enabled(self.retained))
        self.assertFalse(self.running(self.candidate) or self.enabled(self.candidate))
        self.assertTrue((self.journal / "operation").exists())
        # Once the cause is fixed, --recover hands it over again.
        (self.state / f"broken-start-{TIMER}").unlink()
        self.assert_ok(self.run_script(self.phase, "recover", self.sha, OPERATION))
        self.assert_one_scheduler_in_live()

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
