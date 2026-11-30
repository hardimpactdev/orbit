"""The engine consumer moves stop-then-start into the live release container, with the real release commands."""
import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import CONTROLLER, EARLIER, HORIZON, OPERATION, GatewayReleaseFixture

ENGINE = "orbit-gateway-engine.service"


class EngineFixture(GatewayReleaseFixture):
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


class GatewayReleaseEngine(EngineFixture):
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

    def test_the_move_stops_the_host_consumer_before_starting_the_candidate(self):
        (self.state / f"host-{ENGINE}").touch()
        self.assert_ok(self.run_move())
        self.assertEqual(self.engine_events(), [f"stop host {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertEqual(json.loads(self.inventory.read_text())["engine"], "container")

    def test_a_kept_former_live_has_its_engine_stopped_and_disabled(self):
        self.moved()
        self.assert_ok(self.release())
        self.assert_parked("former", self.old)
        self.assertFalse(self.running(self.retained))
        self.assertFalse((self.state / f"{self.retained}-{ENGINE}.enabled").exists())

    def test_a_running_consumer_whose_unit_file_is_gone_still_stops_before_the_candidate_starts(self):
        self.orphaned_host()
        (self.state / "fragment-removed-host").touch()
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop host {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertFalse(self.running("host"))

    def test_without_the_bus_a_former_engine_stops_and_none_starts(self):
        self.moved()
        (self.state / "bus").unlink()
        # An earlier failed start left the engine for a retry, too.
        (self.journal / "retry-background").write_text(ENGINE + "\n")
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop {self.retained} {ENGINE}"])
        self.assertFalse(self.running(self.candidate))
        self.assertIn(self.sha, json.loads(self.inventory.read_text())["verified"])

    def test_without_the_bus_no_engine_moves(self):
        (self.state / "bus").unlink()
        self.orphaned_host()
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [])
        self.assertNotIn("engine", json.loads(self.inventory.read_text()))


if __name__ == "__main__":
    unittest.main()
