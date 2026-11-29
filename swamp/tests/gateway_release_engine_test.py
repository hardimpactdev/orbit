"""The engine consumer moves stop-then-start into the live release container, with the real release commands."""
import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gateway_release_recovery_test import HORIZON, OPERATION, GatewayReleaseFixture

ENGINE = "orbit-gateway-engine.service"


class GatewayReleaseEngine(GatewayReleaseFixture):
    def setUp(self):
        super().setUp()
        (self.root / "nats").mkdir()
        (self.root / "nats/nats.conf").write_text("bus")
        (self.state / f"{self.candidate}-{ENGINE}.unit").touch()

    def consumer(self, machine, revision):
        # A process whose working directory is a checkout at the given commit, as a running consumer reports it.
        checkout = self.root / "consumers" / machine / revision[:12]
        (checkout / "apps/gateway").mkdir(parents=True)
        (checkout / "REVISION").write_text(revision + "\n")
        process = subprocess.Popen(["sleep", "60"], cwd=checkout / "apps/gateway")
        self.addCleanup(process.kill)
        (self.state / f"{machine}-{ENGINE}.pid").write_text(str(process.pid))

    def engine_events(self):
        return [line for line in (self.state / "events").read_text().splitlines() if line.endswith(ENGINE)]

    def release(self):
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        return self.run_script(self.phase, "retire", self.sha, OPERATION)

    def test_a_forward_release_stops_the_former_live_consumer_before_starting_the_candidate(self):
        self.serving_former()
        (self.state / f"{self.retained}-{ENGINE}").touch()
        self.consumer(self.candidate, self.sha)
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop {self.retained} {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertFalse((self.state / f"host-{ENGINE}").exists())

    def test_the_first_release_with_the_fix_takes_the_orphaned_host_consumer_over(self):
        # Today's Node 14: live serves from a container without an engine unit, the host still consumes.
        self.serving_former()
        (self.state / f"host-{ENGINE}").touch()
        self.consumer(self.candidate, self.sha)
        self.assert_ok(self.release())
        self.assertEqual(self.engine_events(), [f"stop host {ENGINE}", f"start {self.candidate} {ENGINE}"])
        self.assertFalse((self.state / f"host-{ENGINE}").exists())
        # Only the new live carries the engine: the Gateway refuses a rollback to the old release without one.
        self.assertEqual(json.loads(self.inventory.read_text())["engine"], [self.sha])

    def test_a_candidate_without_an_engine_unit_keeps_the_host_consumer(self):
        self.serving_former()
        (self.state / f"host-{ENGINE}").touch()
        (self.state / f"{self.candidate}-{ENGINE}.unit").unlink()
        result = self.release()
        self.assertIn("host engine keeps consuming", result.stderr)
        self.assertTrue((self.state / f"host-{ENGINE}").exists())
        self.assertEqual(self.engine_events(), [])

    def test_a_consumer_that_cannot_start_in_the_candidate_hands_back_to_the_host(self):
        self.serving_former()
        (self.state / f"host-{ENGINE}").touch()
        (self.state / f"broken-start-{ENGINE}").touch()
        self.assertIn("background service needs a corrective deployment", self.release().stderr)
        # Exactly one consumer again: the host's, never both and never none.
        self.assertTrue((self.state / f"host-{ENGINE}").exists())
        self.assertFalse((self.state / f"{self.candidate}-{ENGINE}").exists())
        self.assertEqual(self.engine_events()[-1], f"start host {ENGINE}")

    def test_the_move_from_the_host_stops_the_host_consumer_before_starting_the_candidate(self):
        (self.state / f"host-{ENGINE}").touch()
        self.consumer(self.candidate, self.sha)
        self.assert_ok(self.run_move())
        self.assertEqual(self.engine_events(), [f"stop host {ENGINE}", f"start {self.candidate} {ENGINE}"])

    def test_verify_fails_on_a_stale_consumer(self):
        # The candidate consumer runs another commit's checkout: retire fails after the handover.
        self.serving_former()
        self.consumer(self.candidate, self.old)
        result = self.release()
        self.assertIn(f"engine consumer does not run {self.sha}", result.stderr)

    def test_verify_fails_while_a_host_consumer_still_runs(self):
        self.serving_former()
        self.consumer(self.candidate, self.sha)
        self.assert_ok(self.switch())
        # A host consumer that started after the switch recorded the handover still runs an older commit.
        (self.state / f"host-{ENGINE}").touch()
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        self.assertIn("engine consumer does not run", self.run_script(self.phase, "retire", self.sha, OPERATION).stderr)


if __name__ == "__main__":
    unittest.main()
