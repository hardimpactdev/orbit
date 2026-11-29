"""Each process proof lane accepts the executor advertisement its enabled families give: the start/stop lane needs
`docker.container.parity`, and the restart lane the read replay and restart parity inputs of its unit and container primitives."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / 'swamp-proof-guest'))
import clone_lifecycle  # noqa: E402
from process_control import ProcessLane, ProductionLane  # noqa: E402
from process_restart import RestartLane  # noqa: E402

# Recorded on the nested app-dev and app-prod (ORB-6463 proof): the advertisement with `host` and `process` on, then with `docker` too,
# less the process family's actions ADR 0271 row 5 deleted, and with the host family's unit read.
HOST_PROCESS = {'version': '0.1.0', 'actions': [
    'account.ensure', 'account.read', 'ca.trust.ensure', 'config.apply', 'conn.pairing.issue', 'conn.project.ensure', 'conn.session.issue',
    'discard', 'dotenv.ensure', 'file.ensure', 'file.line.ensure', 'file.read', 'hostname.ensure', 'http.probe', 'json.ensure',
    'posix.acl.ensure', 'proof.noop', 'sleep', 'systemd.unit.ensure', 'systemd.unit.read', 'systemd.unit.restart', 'systemd.unit.signal', 'wake'],
    'features': ['posix.acl.tree', 'posix.acl.tree_options', 'systemd.unit.strict', 'systemd.unit.strict_parity']}
WITH_DOCKER = {**HOST_PROCESS, 'actions': sorted([*HOST_PROCESS['actions'], 'docker.container.ensure', 'docker.container.restart']),
               'features': [*HOST_PROCESS['features'], 'docker.container.parity']}
# With `host`, `process` and `docker` on: the restart reads, their replay (ORB-6483) and the restart parity inputs (ORB-6474, ORB-6476).
RESTART = {**WITH_DOCKER, 'actions': sorted([*WITH_DOCKER['actions'], 'docker.container.read']),
           'features': [*WITH_DOCKER['features'], 'docker.container.read_replay', 'docker.container.restart_parity', 'systemd.unit.read_replay',
                        'systemd.unit.restart_parity']}


def lane(kind, advertisement):
    """A lane whose Node answers `advertisement`; no guest is touched."""
    found = object.__new__(kind)
    found.capability, found.node, found.node_id, writes = None, 'app-dev', 2, []
    found.put = lambda node, path, text: writes.append(text)
    found.guest = found.systemctl = lambda *args, **kwargs: ''
    found.helper = lambda *args: advertisement
    found.writes = writes
    return found


class ProcessLaneFeaturesTest(unittest.TestCase):
    def setUp(self):
        # A refused advertisement fails at once instead of waiting out the real poll.
        self.wait_for = clone_lifecycle.wait_for
        clone_lifecycle.wait_for = lambda probe, message, *args: probe() or clone_lifecycle.require(False, message)

    def tearDown(self):
        clone_lifecycle.wait_for = self.wait_for

    def test_the_production_lane_accepts_the_host_and_process_advertisement(self):
        found = lane(ProductionLane, HOST_PROCESS)
        self.assertEqual(found.set_capability(True), HOST_PROCESS)
        self.assertNotIn('docker', found.writes[0].split('\n'))
        self.assertEqual(found.features(), ())

    def test_the_restart_lane_enables_host_and_docker_and_demands_the_read_replay_and_restart_parity_inputs(self):
        found = lane(RestartLane, RESTART)
        self.assertEqual(found.set_capability(True), RESTART)
        self.assertTrue({'host', 'docker'} <= set(found.writes[0].split('\n')))
        for feature in ('systemd.unit.read_replay', 'systemd.unit.restart_parity', 'docker.container.read_replay', 'docker.container.restart_parity'):
            with self.subTest(missing=feature), self.assertRaisesRegex(clone_lifecycle.ProofFailure, feature):
                lane(RestartLane, {**RESTART, 'features': [item for item in RESTART['features'] if item != feature]}).set_capability(True)
        with self.assertRaisesRegex(clone_lifecycle.ProofFailure, 'expected capability'):
            lane(RestartLane, WITH_DOCKER).set_capability(True)

    def test_the_start_stop_lane_enables_docker_and_demands_its_parity_input(self):
        self.assertEqual(lane(ProcessLane, WITH_DOCKER).set_capability(True), WITH_DOCKER)
        without = {**WITH_DOCKER, 'features': HOST_PROCESS['features']}
        with self.assertRaisesRegex(clone_lifecycle.ProofFailure, 'docker.container.parity'):
            lane(ProcessLane, without).set_capability(True)

    def test_an_executor_that_still_reports_a_deleted_process_action_fails_the_lane(self):
        for kind, advertisement in ((ProcessLane, WITH_DOCKER), (RestartLane, RESTART)):
            for deleted in ProcessLane.DELETED:
                with self.subTest(lane=kind.__name__, deleted=deleted), self.assertRaisesRegex(clone_lifecycle.ProofFailure, deleted):
                    lane(kind, {**advertisement, 'actions': sorted([*advertisement['actions'], deleted])}).set_capability(True)

    def test_turning_the_families_off_needs_no_feature(self):
        off = {**HOST_PROCESS, 'actions': ['proof.noop', 'sleep', 'wake'], 'features': []}
        self.assertEqual(lane(ProcessLane, off).set_capability(False), off)


if __name__ == '__main__':
    unittest.main()
