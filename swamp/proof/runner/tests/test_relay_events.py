"""Unit tests for the pure relay event checker (relay_events.py)."""
import sys
import unittest
from pathlib import Path

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import relay_events
from relay_events import Ledger, mutate, wire_once

INSTANCE = 7
THREAD = 't1'


def obs(kind, seq, request_id=None, run='r1', instance_id=INSTANCE, thread=THREAD, event_id=None):
    if event_id is None:
        if kind in ('input', 'approval'):
            event_id = f'{thread}:waiting_for_input:{request_id}'
        elif kind == 'cleared':
            event_id = f'{thread}:input_resolved:{request_id}'
        else:
            event_id = f'{thread}:{kind}:{run}'
    body = {
        'instance_id': instance_id,
        'event_id': event_id,
        'thread_id': thread,
        'project_id': 'p1',
        'delegated': False,
        'occurred_at': '2026-11-10T10:00:00Z',
        'initial': False,
        'type': kind,
    }
    if kind in ('input', 'approval'):
        body.update(request_id=request_id, run_id=run)
    elif kind == 'cleared':
        body['request_id'] = request_id
    return {'seq': seq, 'observation': body}


Q1 = 't1:waiting_for_input:q1'
A2 = 't1:waiting_for_input:a2'
Q1_DONE = 't1:input_resolved:q1'
OPENED = [obs('input', 10, 'q1'), obs('approval', 11, 'a2')]
RESOLVED = [obs('cleared', 20, 'q1')]


def run_green(ledger):
    """Drive the full scenario; return the problems of every transition."""
    steps = [
        ('open', OPENED, [Q1, A2], {'q1': 'input', 'a2': 'approval'}),
        ('cut', [], [], {'q1': 'input', 'a2': 'approval'}),
        ('offline', [], [], {'q1': 'input', 'a2': 'approval'}),
        ('reconnect', RESOLVED, [Q1_DONE], {'a2': 'approval'}),
        ('replay', [], [], {'a2': 'approval'}),
        ('stop', [], [], {'a2': 'approval'}),
    ]
    return [ledger.advance(*step) for step in steps]


class GreenScenarioTest(unittest.TestCase):
    def test_full_scenario_passes(self):
        ledger = Ledger(INSTANCE, THREAD)
        self.assertEqual(run_green(ledger), [[]] * 6)
        self.assertEqual(ledger.seen(), [Q1, A2, Q1_DONE])
        self.assertEqual(ledger.open_requests(), {'a2': 'approval'})

    def test_open_set_after_each_step(self):
        ledger = Ledger(INSTANCE, THREAD)
        run_green(ledger)
        opens = [t['open'] for t in ledger.summary()['transitions']]
        both = {'q1': 'input', 'a2': 'approval'}
        self.assertEqual(opens, [both, both, both, {'a2': 'approval'}, {'a2': 'approval'}, {'a2': 'approval'}])

    def test_summary_shape(self):
        ledger = Ledger(INSTANCE)
        run_green(ledger)
        summary = ledger.summary()
        self.assertEqual(summary['events'], 3)
        self.assertEqual([t['name'] for t in summary['transitions']],
                         ['open', 'cut', 'offline', 'reconnect', 'replay', 'stop'])
        self.assertEqual(summary['transitions'][3]['new'], [Q1_DONE])
        self.assertTrue(all(t['problems'] == [] for t in summary['transitions']))

    def test_other_event_types_allowed_when_listed(self):
        ledger = Ledger(INSTANCE, THREAD)
        records = [obs('turn_finished', 1, run='r9'), obs('work_settled', 2, run='r9'),
                   obs('turn_failed', 3, run='r8'), obs('wait_refused', 4, run='r7')]
        ids = [r['observation']['event_id'] for r in records]
        self.assertEqual(ledger.advance('misc', records, ids, {}), [])
        self.assertEqual(ids[0], 't1:turn_finished:r9')

    def test_other_event_types_unexpected_when_not_listed(self):
        ledger = Ledger(INSTANCE, THREAD)
        problems = ledger.advance('misc', [obs('turn_finished', 1)], [], {})
        self.assertEqual(problems, ['misc: unexpected event t1:turn_finished:r1 '
                                    '(not expected in this transition)'])


class RedSalvageTest(unittest.TestCase):
    def test_lost_resolution_fails_at_reconnect(self):
        ledger = Ledger(INSTANCE, THREAD)
        ledger.advance('open', OPENED, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        ledger.advance('cut', [], [], {'q1': 'input', 'a2': 'approval'})
        ledger.advance('offline', [], [], {'q1': 'input', 'a2': 'approval'})
        problems = ledger.advance('reconnect', [], [Q1_DONE], {'a2': 'approval'})
        self.assertEqual(problems, [
            f'reconnect: event {Q1_DONE} dropped/missing (expected in this transition, not in the stream)',
            'reconnect: request q1 is still open as input but should not be',
        ])
        self.assertEqual(ledger.open_requests(), {'q1': 'input', 'a2': 'approval'})


class InjectionTest(unittest.TestCase):
    def reconnect_after_open(self, records, expect_new=(Q1_DONE,)):
        ledger = Ledger(INSTANCE, THREAD)
        self.assertEqual(ledger.advance('open', OPENED, [Q1, A2], {'q1': 'input', 'a2': 'approval'}), [])
        return ledger.advance('reconnect', records, list(expect_new), {'a2': 'approval'})

    def test_drop_resolution(self):
        records = mutate(RESOLVED, 'drop', Q1_DONE)
        self.assertEqual(records, [])
        problems = self.reconnect_after_open(records)
        self.assertIn(f'reconnect: event {Q1_DONE} dropped/missing (expected in this transition, '
                      'not in the stream)', problems)

    def test_duplicate_resolution(self):
        records = mutate(RESOLVED, 'duplicate', Q1_DONE)
        self.assertEqual(len(records), 2)
        problems = self.reconnect_after_open(records)
        self.assertEqual(problems, [
            f'reconnect: event {Q1_DONE} duplicated (seq 21, first seen at seq 20)'])

    def test_duplicate_wait_event(self):
        records = mutate(OPENED, 'duplicate', A2)
        ledger = Ledger(INSTANCE, THREAD)
        problems = ledger.advance('open', records, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        self.assertEqual(problems, [f'open: event {A2} duplicated (seq 12, first seen at seq 11)'])

    def test_drop_wait_event(self):
        records = mutate(OPENED, 'drop', A2)
        problems = Ledger(INSTANCE, THREAD).advance(
            'open', records, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        self.assertIn(f'open: event {A2} dropped/missing (expected in this transition, '
                      'not in the stream)', problems)
        self.assertIn('open: request a2 expected open as approval but is not open', problems)

    def test_duplicate_shifts_later_records(self):
        records = mutate(OPENED, 'duplicate', Q1)
        self.assertEqual([r['seq'] for r in records], [10, 11, 12])

    def test_mutate_leaves_input_alone(self):
        before = [dict(r) for r in OPENED]
        mutate(OPENED, 'drop', Q1)
        mutate(OPENED, 'duplicate', Q1)
        self.assertEqual(OPENED, before)

    def test_mutate_absent_event_raises(self):
        for how in ('drop', 'duplicate'):
            with self.assertRaises(ValueError):
                mutate(OPENED, how, 't1:nope:x')
        with self.assertRaises(ValueError):
            mutate(OPENED, 'reorder', Q1)

    def test_resolution_twice_across_reconnect_and_replay(self):
        ledger = Ledger(INSTANCE, THREAD)
        ledger.advance('open', OPENED, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        self.assertEqual(ledger.advance('reconnect', RESOLVED, [Q1_DONE], {'a2': 'approval'}), [])
        problems = ledger.advance('replay', [obs('cleared', 30, 'q1')], [], {'a2': 'approval'})
        self.assertEqual(problems, [f'replay: event {Q1_DONE} duplicated (seq 30, first seen at seq 20)'])
        self.assertEqual(ledger.open_requests(), {'a2': 'approval'})

    def test_resolved_unknown(self):
        problems = Ledger(INSTANCE).advance('x', [obs('cleared', 1, 'ghost')],
                                            ['t1:input_resolved:ghost'], {})
        self.assertEqual(problems, ['x: request ghost resolved unknown (it was never opened)'])

    def test_resolved_twice_with_other_thread(self):
        # same request id resolved under two thread ids: second close is a double resolve
        ledger = Ledger(INSTANCE)
        ledger.advance('open', [obs('input', 1, 'q1')], [Q1], {'q1': 'input'})
        ledger.advance('close', [obs('cleared', 2, 'q1')], [Q1_DONE], {})
        problems = ledger.advance('again', [obs('cleared', 3, 'q1', thread='t2')],
                                  ['t2:input_resolved:q1'], {})
        self.assertEqual(problems, ['again: request q1 resolved twice'])

    def test_open_twice(self):
        ledger = Ledger(INSTANCE)
        ledger.advance('a', [obs('input', 1, 'q1')], [Q1], {'q1': 'input'})
        problems = ledger.advance('b', [obs('approval', 2, 'q1', thread='t2')],
                                  ['t2:waiting_for_input:q1'], {'q1': 'input'})
        self.assertEqual(problems, ['b: request q1 opened twice (already open as input)'])

    def test_kind_mismatch(self):
        ledger = Ledger(INSTANCE, THREAD)
        problems = ledger.advance('open', OPENED, [Q1, A2], {'q1': 'approval', 'a2': 'approval'})
        self.assertEqual(problems, ['open: request q1 is open as input, expected approval'])

    def test_order_difference(self):
        problems = Ledger(INSTANCE, THREAD).advance(
            'open', OPENED, [A2, Q1], {'q1': 'input', 'a2': 'approval'})
        self.assertEqual(len(problems), 1)
        self.assertIn('open: events out of order', problems[0])

    def test_wrong_event_id_format(self):
        bad = obs('cleared', 20, 'q1', event_id='t1:input_resolved:other')
        ledger = Ledger(INSTANCE, THREAD)
        ledger.advance('open', OPENED, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        problems = ledger.advance('reconnect', [bad], [Q1_DONE], {'q1': 'input', 'a2': 'approval'})
        self.assertIn("reconnect: bad event id: cleared event_id 't1:input_resolved:other' "
                      "should be 't1:input_resolved:q1'", problems)

    def test_wrong_thread(self):
        problems = Ledger(INSTANCE, THREAD).advance(
            'open', [obs('input', 1, 'q1', thread='t9')], [], {})
        self.assertEqual(problems, ["open: event t9:waiting_for_input:q1 (seq 1) has thread_id "
                                    "'t9', expected 't1'"])


class RecordHygieneTest(unittest.TestCase):
    def test_wrong_instance_id(self):
        record = obs('input', 10, 'q1', instance_id=8)
        problems = Ledger(INSTANCE, THREAD).advance('open', [record], [], {})
        self.assertEqual(problems, [f'open: event {Q1} (seq 10) has instance_id 8, expected {INSTANCE}'])

    def test_non_increasing_seq_within_transition(self):
        records = [obs('input', 10, 'q1'), obs('approval', 10, 'a2')]
        problems = Ledger(INSTANCE, THREAD).advance(
            'open', records, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        self.assertEqual(problems, [f'open: seq 10 of event {A2} is not greater than previous seq 10'])

    def test_non_increasing_seq_across_transitions(self):
        ledger = Ledger(INSTANCE, THREAD)
        ledger.advance('open', OPENED, [Q1, A2], {'q1': 'input', 'a2': 'approval'})
        problems = ledger.advance('reconnect', [obs('cleared', 5, 'q1')], [Q1_DONE], {'a2': 'approval'})
        self.assertEqual(problems, [f'reconnect: seq 5 of event {Q1_DONE} is not greater than previous seq 11'])

    def test_seq_gap_allowed(self):
        records = [obs('input', 10, 'q1'), obs('approval', 500, 'a2')]
        self.assertEqual(Ledger(INSTANCE, THREAD).advance(
            'open', records, [Q1, A2], {'q1': 'input', 'a2': 'approval'}), [])

    def test_malformed_records_do_not_raise(self):
        junk = [None, 5, 'x', {}, {'seq': 'a'}, {'seq': 1}, {'seq': 1, 'observation': []},
                {'seq': 1, 'observation': {'instance_id': INSTANCE}},
                {'seq': 1, 'observation': {'instance_id': INSTANCE, 'event_id': 'e', 'thread_id': 't1',
                                           'type': 'bogus'}},
                {'seq': True, 'observation': {}}]
        ledger = Ledger(INSTANCE, THREAD)
        problems = ledger.advance('open', junk, [], {})
        self.assertEqual(len(problems), len(junk))
        self.assertTrue(all(p.startswith('open: malformed record') for p in problems))
        self.assertEqual(ledger.seen(), [])

    def test_request_without_request_id(self):
        record = obs('input', 1, 'q1')
        del record['observation']['request_id']
        problems = Ledger(INSTANCE, THREAD).advance('open', [record], [], {})
        self.assertEqual(problems, [f"open: bad event id: input event {Q1!r} has no request_id"])

    def test_records_not_a_list(self):
        problems = Ledger(INSTANCE).advance('open', None, [], {})
        self.assertEqual(problems, ['open: records is not a list'])


class WireOnceTest(unittest.TestCase):
    def test_zero_one_two(self):
        wire = [r['observation'] for r in OPENED + RESOLVED]
        wire.append(dict(wire[0]))  # replayed q1 wait
        self.assertEqual(wire_once(wire, [A2, Q1_DONE]), [])
        self.assertEqual(wire_once(wire, ['t1:turn_finished:r1']),
                         ['wire: event t1:turn_finished:r1 appeared 0 times, expected exactly once'])
        self.assertEqual(wire_once(wire, [Q1]),
                         [f'wire: event {Q1} appeared 2 times, expected exactly once'])

    def test_bad_wire_records_are_ignored(self):
        self.assertEqual(wire_once([None, 3, {}], [Q1]),
                         [f'wire: event {Q1} appeared 0 times, expected exactly once'])


if __name__ == '__main__':
    unittest.main()
