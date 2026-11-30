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

COPY, SIBLING, NODE, DEFAULT = 7, 8, 2, 1


def answer(instance, state='clean', reason=None, **fields):
    return {'instance_id': instance, 'state': state, 'reason': reason, 'read_at': 'now', 'duration_ms': 5, 'baseline': 'recorded',
            'head': 'main', 'head_commit': None, 'uncommitted': 0, 'unpushed': 0, 'modified': {'count': 0, 'names': []},
            'untracked': {'count': 0, 'names': []}, 'commits': {'count': 0, 'branch_count': 0, 'branches': [], 'head': 0},
            'stashes': {'count': 0, 'names': []}, **fields}


class Lane(CloneLane):
    """The lane with every host call replaced: Conn answers by the copy's phase and the bus records the orders the path sends."""

    def __init__(self, sibling_state='clean', pages=(), duration=5, sibling_duration=40, bulk_orders=4, default_pages=(0,), moved_orders=5):
        self.clones = {'composed': {'instance': COPY}, 'sibling': {'instance': SIBLING}}
        self.node_id, self.composed, self.phase, self.sibling_state = NODE, None, 'clean', sibling_state
        self.bus, self.bus_lock, self.records = [], threading.Lock(), {}
        self.conn_before = None
        self.pages, self.duration, self.sibling_duration, self.bulk_orders = pages, duration, sibling_duration, bulk_orders
        self.default_pages, self.moved_orders = default_pages, moved_orders
        self.default = DEFAULT

    def api(self, method, path, body=None, key=None):
        return 200, {'conn': True}, {}

    def watch_reads(self):
        pass

    def stop_watch(self):
        pass

    def set_composed(self, enabled):
        self.composed = self.composed_state = enabled
        self.cold = False

    def db(self, sql):
        return []

    def record(self, name, data):
        self.records[name] = data

    def workspace(self, instance, script):
        if instance == DEFAULT:
            return
        for marker, phase in (('orbit-proof-behind "$', 'behind'), ('branch -D', 'back'), ('orbit-proof-work', 'work'), ('\\377', 'lossy'),
                              ('refs/heads/orbit-proof-moved', 'moved'), ('refs/heads/orbit-proof-bulk', 'paged')):
            if marker in script:
                self.phase = phase

    def conn(self, method, path, body=None, key=None):
        target = int(path.split('/')[1])
        # Each request takes its own milliseconds, as a real one does, so the bus window holds only its orders.
        time.sleep(0.003)
        now = int(time.time() * 1000)
        if target == SIBLING:
            with self.bus_lock:
                self.bus.append({'event': 'order', 'target': str(NODE), 'action': 'git.worktree.read', 'at_ms': now, 'send': 0, 'reachable_skips': []})
            time.sleep(0.003)
            return 200, {**answer(SIBLING, self.sibling_state, None if self.sibling_state != 'unknown' else 'timeout'), 'duration_ms': self.sibling_duration}, {}, 40
        actions = list(CloneLane.COMPOSED) + ['git.history.read'] * 4 if self.composed else ['instance.work_read']
        if self.composed and self.phase in ('paged', 'moved'):
            actions = ['git.worktree.read', 'git.worktree.read'] + ['git.history.read'] * ((self.bulk_orders if self.phase == 'paged' else self.moved_orders) - 2)
        # The copy's pages of lost commits (`pages`) come first; the default's list of its commits past the copy rides on the next.
        skips = [[skip] for skip in self.pages] if self.composed and self.phase == 'moved' else []
        default_at = len(skips) + 3 if self.composed and self.phase in ('paged', 'moved') else None
        with self.bus_lock:
            first = len(self.bus) + 1
            self.bus.extend({'event': 'order', 'target': str(NODE if self.composed else COPY), 'action': action, 'at_ms': now, 'send': first + index,
                             'at': 'instance-1' if index == default_at else f'instance-{COPY}',
                             'reachable_skips': list(self.default_pages) if index == default_at else (skips[index] if index < len(skips) else [])}
                            for index, action in enumerate(actions))
        time.sleep(0.003)
        found = {
            'clean': answer(COPY), 'back': answer(COPY), 'behind': answer(COPY, head='orbit-proof-behind'),
            'work': answer(COPY, 'dirty', unpushed=1, stashes={'count': 1, 'names': ['x']}, untracked={'count': 1, 'names': ['u']},
                           modified={'count': 1, 'names': ['m']}),
            'lossy': answer(COPY, 'dirty', head='orbit-proof-�', untracked={'count': 2, 'names': ['orbit-proof-�.txt']}),
            'moved': answer(COPY, 'dirty', baseline='default_now', unpushed=1201),
            'paged': answer(COPY, 'dirty', baseline='default_now', unpushed=4991),
        }[self.phase]
        return 200, {**found, 'duration_ms': self.duration}, {}, 120


class WorkComposeTest(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.object(clone_lifecycle, 'WORK_REPLY_GRACE', 0)
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_compares_every_state_with_conns_four_value_answer(self):
        lane = Lane()
        lane.work_compose('composed', 'sibling')
        states = [row['state'] for row in lane.records['work-read-composed']['states']]
        self.assertEqual(states, ['clean', 'behind main', 'local work', 'names that are not UTF-8', 'default moved, held step',
                                  '5,000 lost commits, nothing inherited'])

    def test_the_5000_lost_shape_with_nothing_inherited_takes_three_orders(self):
        with self.assertRaisesRegex(ProofFailure, 'commits in 5 orders'):
            Lane(bulk_orders=5).work_compose('composed', 'sibling')

    def test_the_moved_default_pages_no_lost_commit_and_lists_its_own_in_one_page(self):
        for kwargs in ({'pages': (0, 1090)}, {'default_pages': ()}, {'default_pages': (0, 1090)}, {'moved_orders': 6}):
            with self.subTest(**kwargs), self.assertRaisesRegex(ProofFailure, 'the moved default read'):
                Lane(**kwargs).work_compose('composed', 'sibling')

    def test_the_readers_own_duration_holds_the_budget_apart_from_http(self):
        with self.assertRaisesRegex(ProofFailure, 'clean: the composed read took 4250 ms in the Gateway'):
            Lane(duration=4250).work_compose('composed', 'sibling')

    def test_the_sibling_must_read_clean_within_its_margin(self):
        with self.assertRaisesRegex(ProofFailure, 'before: the sibling read dirty/None in 1 orders and 40 ms: clean failed'):
            Lane('dirty').work_compose('composed', 'sibling')
        with self.assertRaisesRegex(ProofFailure, 'before: the sibling read clean/None in 1 orders and 2001 ms: within 2000 ms failed'):
            Lane(sibling_duration=2001).work_compose('composed', 'sibling')

    def test_the_executor_restarts_only_when_the_switch_changes_and_marks_the_next_read_cold(self):
        lane = object.__new__(CloneLane)
        lane.node, lane.node_id, lane.restarts = 'app-dev', NODE, 0
        lane.put = lambda node, path, content: None
        lane.guest = lambda *args, **kwargs: None

        def systemctl(node, *args):
            lane.restarts += 1

        lane.systemctl = systemctl
        # Composed: the catalogue reads with both git features and no `instance.work_read`; old: `instance.work_read` alone.
        lane.helper = lambda *args: ({'actions': list(CloneLane.COMPOSED), 'features': list(CloneLane.GIT_FEATURES)} if lane.composed_state
                                     else {'actions': ['instance.work_read'], 'features': []})
        for enabled in (True, True, False, False, True):
            lane.set_composed(enabled)
        self.assertEqual(lane.restarts, 3)
        self.assertTrue(lane.cold)

    def test_the_composed_switch_waits_for_a_report_without_work_read_and_with_both_git_features(self):
        reports = {
            'instance.work_read still reported': {'actions': ['instance.work_read', *CloneLane.COMPOSED], 'features': list(CloneLane.GIT_FEATURES)},
            'no git.at_safe_directory': {'actions': list(CloneLane.COMPOSED), 'features': ['git.at_overridden_keys']},
            'no git.at_overridden_keys': {'actions': list(CloneLane.COMPOSED), 'features': ['git.at_safe_directory']},
            'a catalogue read missing': {'actions': list(CloneLane.COMPOSED[1:]), 'features': list(CloneLane.GIT_FEATURES)},
        }
        real_wait = clone_lifecycle.wait_for
        for label, report in reports.items():
            with self.subTest(label), mock.patch.object(clone_lifecycle, 'wait_for',
                                                        lambda read, message, seconds: real_wait(read, message, 0.01, 0.001)):
                lane = object.__new__(CloneLane)
                lane.node, lane.node_id = 'app-dev', NODE
                lane.put = lane.guest = lane.systemctl = lambda *args, **kwargs: None
                lane.helper = lambda *args, report=report: report
                with self.assertRaisesRegex(ProofFailure, r'did not advertise the composed read \(True\)'):
                    lane.set_composed(True)
        # The old mode takes instance.work_read alone.
        with mock.patch.object(clone_lifecycle, 'wait_for', lambda read, message, seconds: real_wait(read, message, 0.01, 0.001)):
            lane = object.__new__(CloneLane)
            lane.node, lane.node_id = 'app-dev', NODE
            lane.put = lane.guest = lane.systemctl = lambda *args, **kwargs: None
            lane.helper = lambda *args: {'actions': ['instance.work_read', *CloneLane.COMPOSED], 'features': list(CloneLane.GIT_FEATURES)}
            with self.assertRaisesRegex(ProofFailure, r'did not advertise the composed read \(False\)'):
                lane.set_composed(False)

    def test_an_unknown_sibling_fails_before_any_comparison(self):
        with self.assertRaisesRegex(ProofFailure, 'before: the sibling read unknown/timeout in 1 orders'):
            Lane('unknown').work_compose('composed', 'sibling')


if __name__ == '__main__':
    unittest.main()
