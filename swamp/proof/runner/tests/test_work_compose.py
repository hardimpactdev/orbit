"""CloneLane.work_compose against a stand-in Gateway: Conn's four-value answer, a healthy sibling and the bus attribution."""
import sys
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parents[4] / 'tools/swamp-proof-guest'))
import clone_lifecycle  # noqa: E402
from clone_lifecycle import CloneLane, ProofFailure  # noqa: E402

COPY, SIBLING, NODE = 7, 8, 2


def answer(instance, state='clean', reason=None, **fields):
    return {'instance_id': instance, 'state': state, 'reason': reason, 'read_at': 'now', 'duration_ms': 5, 'baseline': 'recorded',
            'head': 'main', 'head_commit': None, 'uncommitted': 0, 'unpushed': 0, 'modified': {'count': 0, 'names': []},
            'untracked': {'count': 0, 'names': []}, 'commits': {'count': 0, 'branch_count': 0, 'branches': [], 'head': 0},
            'stashes': {'count': 0, 'names': []}, **fields}


class Lane(CloneLane):
    """The lane with every host call replaced: Conn answers by the copy's phase and the bus records the orders the path sends."""

    def __init__(self, sibling_state='clean'):
        self.clones = {'composed': {'instance': COPY}, 'sibling': {'instance': SIBLING}}
        self.node_id, self.composed, self.phase, self.sibling_state = NODE, None, 'clean', sibling_state
        self.bus, self.bus_lock, self.records = [], threading.Lock(), {}
        self.conn_before = None

    def api(self, method, path, body=None, key=None):
        return 200, {'conn': True}, {}

    def watch_reads(self):
        pass

    def stop_watch(self):
        pass

    def set_composed(self, enabled):
        self.composed = enabled

    def db(self, sql):
        self.phase = 'paged'
        return []

    def record(self, name, data):
        self.records[name] = data

    def workspace(self, instance, script):
        for marker, phase in (('orbit-proof-behind "$', 'behind'), ('branch -D', 'back'), ('orbit-proof-work', 'work'), ('\\377', 'lossy'), ('bulk', 'paged')):
            if marker in script:
                self.phase = phase

    def conn(self, method, path, body=None, key=None):
        target = int(path.split('/')[1])
        # Each request takes its own milliseconds, as a real one does, so the bus window holds only its orders.
        time.sleep(0.003)
        now = int(time.time() * 1000)
        if target == SIBLING:
            return 200, answer(SIBLING, self.sibling_state, None if self.sibling_state != 'unknown' else 'timeout'), {}, 40
        actions = list(CloneLane.COMPOSED) + ['git.history.read'] * 4 if self.composed else ['instance.work_read']
        with self.bus_lock:
            self.bus.extend({'event': 'order', 'target': str(NODE if self.composed else COPY), 'action': action, 'at_ms': now} for action in actions)
        time.sleep(0.003)
        found = {
            'clean': answer(COPY), 'back': answer(COPY), 'behind': answer(COPY, head='orbit-proof-behind'),
            'work': answer(COPY, 'dirty', unpushed=1, stashes={'count': 1, 'names': ['x']}, untracked={'count': 1, 'names': ['u']},
                           modified={'count': 1, 'names': ['m']}),
            'lossy': answer(COPY, 'dirty', head='orbit-proof-�', untracked={'count': 2, 'names': ['orbit-proof-�.txt']}),
            'paged': answer(COPY, 'dirty', baseline='default_now', unpushed=4991),
        }[self.phase]
        return 200, found, {}, 120


class WorkComposeTest(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.object(clone_lifecycle, 'WORK_REPLY_GRACE', 0)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_compares_every_state_with_conns_four_value_answer(self):
        lane = Lane()
        lane.work_compose('composed', 'sibling')
        states = [row['state'] for row in lane.records['work-read-composed']['states']]
        self.assertEqual(states, ['clean', 'behind main', 'local work', 'names that are not UTF-8', '5,000 lost commits paged'])

    def test_an_unknown_sibling_fails_before_any_comparison(self):
        with self.assertRaisesRegex(ProofFailure, 'before: the sibling read unknown/timeout'):
            Lane('unknown').work_compose('composed', 'sibling')


if __name__ == '__main__':
    unittest.main()
