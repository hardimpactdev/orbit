"""The engine consumer moves stop-then-start into the live release container, with the real release commands."""
import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import CONTROLLER, EARLIER, HORIZON, OPERATION, GatewayReleaseFixture

ENGINE = "orbit-gateway-engine.service"


class GatewayReleaseEngine(GatewayReleaseFixture):
    def setUp(self):
        super().setUp()
        (self.state / "bus").touch()
        (self.state / f"{self.candidate}-{ENGINE}.unit").touch()
        (self.state / f"{self.candidate}-{ENGINE}.ready").touch()
        self.consumer(self.candidate, self.sha)

    def consumer(self, machine, revision):
        # A process whose working directory is a checkout at the given commit, as a running consumer reports it.
        checkout = self.root / "consumers" / machine / revision[:12]
        (checkout / "apps/gateway").mkdir(parents=True, exist_ok=True)
        (checkout / "REVISION").write_text(revision + "\n")
        process = subprocess.Popen(["sleep", "120"], cwd=checkout / "apps/gateway")
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        (self.state / f"{machine}-{ENGINE}.pid").write_text(str(process.pid))

    def engine_events(self):
        return [line for line in (self.state / "events").read_text().splitlines() if line.endswith(ENGINE)]

    def running(self, machine):
        return (self.state / f"{machine}-{ENGINE}").exists()

    def moved(self, inventory=None):
        """Serve the former live from a container that already owns the engine, as a release with the fix leaves it."""
        self.serving_former()
        record = json.loads(self.inventory.read_text())
        self.inventory.write_text(json.dumps({**record, "engine": "container", **(inventory or {})}))
        (self.state / f"{self.retained}-{ENGINE}").touch()
        (self.state / f"{self.retained}-{ENGINE}.enabled").touch()

    def orphaned_host(self):
        """Today's Node 14: live serves from a container without an engine unit, the host still consumes."""
        self.serving_former()
        (self.state / f"host-{ENGINE}").touch()
        (self.state / f"host-{ENGINE}.enabled").touch()

    def release(self):
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        return self.run_script(self.phase, "retire", self.sha, OPERATION)

    def assert_failed_with_owner(self, result, owner):
        # Exactly one consumer, the previous owner's; the release fails with its handover open and live unverified.
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{owner} consumes again", result.stderr)
        self.assertTrue(self.running(owner))
        self.assertFalse(self.running(self.candidate))
        self.assertTrue((self.journal / "operation").exists())
        self.assertNotIn(self.sha, json.loads(self.inventory.read_text()).get("verified", []))
        self.assertNotIn("engine", json.loads(self.inventory.read_text()) if owner == "host" else {})

    def test_a_forward_release_stops_the_former_live_consumer_before_starting_the_candidate(self):
        self.moved()
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop {self.retained} {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertEqual(json.loads(self.inventory.read_text())["engine"], "container")

    def test_a_rollback_to_a_release_with_the_fix_stops_live_then_starts_the_target(self):
        # The target is the stopped old that a release with the fix left; it starts as the candidate of the switch.
        self.moved({"old": self.sha, "verified": [self.old, self.sha]})
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop {self.retained} {ENGINE}", f"start {self.candidate} {ENGINE}"])

    def test_the_first_release_with_the_fix_takes_the_host_consumer_over_and_keeps_no_engineless_old(self):
        self.orphaned_host()
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop host {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertFalse(self.running("host"))
        # The former live has no engine unit: the takeover deletes it instead of keeping it as old.
        self.assertIn("delete former", (self.state / "events").read_text())
        self.assertFalse((self.state / "former").exists())
        self.assertEqual(json.loads(self.inventory.read_text()),
                         {"version": 2, "live": self.sha, "old": None, "verified": [self.sha], "host_retired": True,
                          "engine": "container"})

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

    def test_the_move_stops_the_host_consumer_before_starting_the_candidate(self):
        (self.state / f"host-{ENGINE}").touch()
        self.assert_ok(self.run_move())
        self.assertEqual(self.engine_events(), [f"stop host {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertEqual(json.loads(self.inventory.read_text())["engine"], "container")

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

    def test_a_kept_former_live_has_its_engine_stopped_and_disabled(self):
        self.moved()
        self.assert_ok(self.release())
        self.assert_parked("former", self.old)
        self.assertFalse(self.running(self.retained))
        self.assertFalse((self.state / f"{self.retained}-{ENGINE}.enabled").exists())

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
        (self.state / f"broken-public-container-{self.sha}").unlink()
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assertIn(self.sha, json.loads(self.inventory.read_text())["verified"])
        self.assertTrue(self.running(self.candidate))
        self.assertFalse(self.running("host"))

    def test_without_the_bus_no_engine_moves(self):
        (self.state / "bus").unlink()
        self.orphaned_host()
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [])
        self.assertNotIn("engine", json.loads(self.inventory.read_text()))


if __name__ == "__main__":
    unittest.main()
