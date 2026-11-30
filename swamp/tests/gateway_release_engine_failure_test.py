"""Failure paths of the engine handover: every one ends with exactly one consumer and nothing verified by mistake."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_engine_test import ENGINE, EngineFixture
from gateway_release_recovery_test import CONTROLLER, EARLIER, HORIZON, OPERATION


class GatewayReleaseEngineFailure(EngineFixture):
    def test_a_failed_stop_lookup_keeps_the_candidate_consumer_stopped(self):
        self.orphaned_host()
        (self.state / "broken-query-host").touch()
        result = self.release()
        self.assertIn(f"cannot read {ENGINE} on host", result.stderr)
        self.assertFalse(self.running(self.candidate))
        self.assertTrue((self.journal / "operation").exists())

    def test_a_candidate_without_an_engine_unit_is_refused_before_the_switch(self):
        self.orphaned_host()
        (self.state / f"{self.candidate}-{ENGINE}.unit").unlink()
        result = self.switch()
        self.assertIn("the candidate has no engine unit", result.stderr)
        self.assertFalse((self.journal / "operation").exists())
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.old)
        self.assertTrue(self.running("host"))

    def test_a_failed_start_on_the_first_takeover_gives_the_engine_back_to_the_host_and_never_verifies(self):
        self.orphaned_host()
        (self.state / f"broken-start-{ENGINE}").touch()
        self.assert_failed_with_owner(self.release(), "host")
        # A replay cannot turn the failure into success while the consumer still cannot start.
        self.assert_failed_with_owner(self.run_script(self.console, "--recover"), "host")
        self.assertFalse((self.state / "seed-from").exists())
        # Once the cause is fixed, --recover completes the same handover.
        (self.state / f"broken-start-{ENGINE}").unlink()
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assertFalse(self.running("host"))
        self.assertTrue(self.running(self.candidate))
        self.assertEqual(json.loads(self.inventory.read_text())["engine"], "container")

    def test_a_failed_start_on_a_forward_release_gives_the_engine_back_to_the_former_live(self):
        self.moved()
        (self.state / f"broken-start-{ENGINE}").touch()
        self.assert_failed_with_owner(self.release(), self.retained)
        self.assertEqual((self.state / "former").read_text().strip() or "Running", "Running")

    def test_a_failed_start_on_the_move_gives_the_engine_back_to_the_host(self):
        (self.state / f"host-{ENGINE}").touch()
        (self.state / f"broken-start-{ENGINE}").touch()
        result = self.run_move()
        self.assertIn("host consumes again", result.stderr)
        self.assertTrue(self.running("host"))
        self.assertFalse(self.running(self.candidate))

    def test_a_crash_looping_consumer_is_not_ready(self):
        self.orphaned_host()
        (self.state / f"crashloop-{self.candidate}").touch()
        self.assert_failed_with_owner(self.release(), "host")

    def test_a_consumer_at_another_commit_is_not_ready(self):
        self.orphaned_host()
        self.consumer(self.candidate, self.old)
        self.assert_failed_with_owner(self.release(), "host")

    def test_an_interrupted_drain_then_reboot_never_keeps_a_former_live_whose_engine_is_still_enabled(self):
        self.moved()
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        self.assert_interrupted(self.run_script(self.phase, "retire", self.sha, OPERATION, interrupt=f"before {self.retained} drain"))
        # The Node reboots: the former live, already without autostart, stays stopped with its engine unit enabled.
        (self.state / "former").write_text("Stopped")
        (self.state / f"{self.retained}-{ENGINE}").unlink(missing_ok=True)
        (self.state / f"{self.retained}-{ENGINE}.enabled").touch()
        self.assert_ok(self.run_script(self.console, "--recover"))
        # Its units were never confirmed quiet, so it is not kept: no rollback build can boot a second engine.
        self.assertFalse((self.state / "former").exists())
        self.assertIsNone(json.loads(self.inventory.read_text())["old"])
        self.assertTrue(self.running(self.candidate))
        # A rollback build to the former live is refused: it is gone, not parked with an enabled engine.
        rollback = self.run_script(self.mirror / CONTROLLER, "build", self.old, OPERATION, "false", "{}", "true")
        self.assertIn("is not the retained", rollback.stderr)
        self.assertFalse((self.state / "former").exists())

    def test_recover_after_a_deferred_public_failure_never_verifies_without_a_consumer(self):
        self.moved()
        (self.state / f"broken-public-container-{self.sha}").touch()
        self.assertIn("public check failed", self.release().stderr)
        self.assertFalse((self.journal / "operation").exists())
        # The selected consumer stops; HTTP recovers.
        (self.state / f"{self.candidate}-{ENGINE}").unlink()
        (self.state / f"broken-public-container-{self.sha}").unlink()
        result = self.run_script(self.console, "--recover")
        self.assertIn("engine consumer does not run", result.stderr)
        self.assertNotIn(self.sha, json.loads(self.inventory.read_text())["verified"])
        self.assertNotEqual(self.run_script(self.phase, "public-ready", self.sha, OPERATION).returncode, 0)
        self.assertNotIn(self.sha, json.loads(self.inventory.read_text())["verified"])

    def test_a_failed_public_check_on_the_takeover_with_an_old_release_leaves_a_recoverable_gateway(self):
        self.orphaned_host()
        record = json.loads(self.inventory.read_text())
        self.inventory.write_text(json.dumps({**record, "old": EARLIER, "verified": [self.old, EARLIER]}))
        (self.state / "earlier").write_text("Stopped")
        (self.state / f"gateway-{EARLIER[:12]}-boot").write_text("false")
        (self.state / f"broken-public-container-{self.sha}").touch()
        result = self.release()
        self.assertIn("public check failed", result.stderr)
        self.assertNotIn("more than two", result.stderr)
        # Neither engine-less release stays; the handover is closed, so a fix and --recover verify the new live.
        self.assertFalse((self.state / "former").exists())
        self.assertFalse((self.state / "earlier").exists())
        self.assertFalse((self.journal / "operation").exists())
        self.assertIsNone(json.loads(self.inventory.read_text())["old"])
        # A corrective build is not refused by the broken live's public check, and does not verify it.
        build = self.direct("build", "false", "{}", "false")
        self.assertNotIn("has not passed its public check", build.stderr)
        self.assertIn("already serves", build.stderr)
        self.assertNotIn(self.sha, json.loads(self.inventory.read_text())["verified"])
        (self.state / f"broken-public-container-{self.sha}").unlink()
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assertIn(self.sha, json.loads(self.inventory.read_text())["verified"])
        self.assertTrue(self.running(self.candidate))
        self.assertFalse(self.running("host"))

    def test_a_failed_candidate_check_after_the_host_stopped_hands_the_engine_back(self):
        self.orphaned_host()
        (self.state / "broken-probe").touch()
        self.assert_failed_with_owner(self.release(), "host")

    def test_a_bus_query_failing_after_the_switch_cannot_waive_the_required_engine(self):
        self.orphaned_host()
        self.assert_ok(self.switch())
        (self.state / "broken-bus").touch()
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        self.assert_ok(self.run_script(self.phase, "retire", self.sha, OPERATION))
        self.assertTrue(self.running(self.candidate))
        self.assertFalse(self.running("host"))

    def test_the_quiet_marker_is_durable_before_quiesce_ends_and_its_removal_before_a_hand_back(self):
        self.moved()
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        self.assert_ok(self.run_script(self.phase, "quiesce", self.sha, OPERATION))
        events = (self.state / "events").read_text().splitlines()
        self.assertTrue((self.journal / "quiet").exists())
        self.assertEqual([e for e in events if e.startswith("sync")][-1], "sync quiet=True")
        # A replay whose candidate consumer cannot start syncs the removal before the former live consumes again.
        (self.state / f"broken-start-{ENGINE}").touch()
        (self.state / f"{self.candidate}-{ENGINE}").unlink(missing_ok=True)
        (self.state / f"{self.retained}-{ENGINE}").touch()
        self.assertIn("consumes again", self.run_script(self.phase, "retire", self.sha, OPERATION).stderr)
        events = (self.state / "events").read_text().splitlines()
        restart = max(i for i, e in enumerate(events) if e == f"start {self.retained} {ENGINE}")
        self.assertIn("sync quiet=False", events[restart - 3:restart])
        self.assertFalse((self.journal / "quiet").exists())


if __name__ == "__main__":
    unittest.main()
