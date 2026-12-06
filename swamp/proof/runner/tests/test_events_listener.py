"""The `events` step and its Reverb listener (steps.py `events`, `listener_alive`): a listener that ended is the fleet's failure (Infra),
reported with why it ended, never a missing product event."""
import subprocess
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import steps  # noqa: E402

CAPTURE = '/run/orbit-proof-events/case.jsonl'
FRAME = '{"event":"operation.updated","channel":"private-orbit","data":{"id":7,"data":{"status":"succeeded"}}}\n'


class Fleet:
    def __init__(self, captured='', closed=''):
        self.captured, self.closed, self.commands = captured, closed, []

    def sh(self, node, command, timeout=60, stdin_text=None):
        self.commands.append(command)
        if command.startswith(f'cat {CAPTURE}.closed'):
            return subprocess.CompletedProcess(command, 0 if self.closed else 1, self.closed, '')
        if command == f'cat {CAPTURE}':
            return subprocess.CompletedProcess(command, 0, self.captured, '')
        return subprocess.CompletedProcess(command, 0, '', '')


class Listener:
    def __init__(self, output=None):
        self.output = output

    def ended(self):
        return self.output


def run(fleet, listener):
    return SimpleNamespace(fleet=fleet, event_capture=CAPTURE, event_listener=listener, calls=0, evidence_text=lambda name, text: None)


WANTED = {'has': [{'event': 'operation.updated', 'where': [{'path': 'data.id', 'equals': 7}]}], 'seconds': 1}


class EventsListener(unittest.TestCase):
    def test_a_listener_that_exited_before_the_wait_is_an_infra_failure_with_its_output(self):
        with self.assertRaisesRegex(steps.Infra, 'the Reverb listener ended: PHP Fatal error: RuntimeException: Reverb disconnected'):
            steps.events(run(Fleet(), Listener('PHP Fatal error: RuntimeException: Reverb disconnected')), WANTED)

    def test_a_closed_marker_names_why_the_listener_stopped_when_events_are_missing(self):
        with self.assertRaisesRegex(steps.Infra, 'Reverb refused the subscription'):
            steps.events(run(Fleet(closed='RuntimeException: Reverb refused the subscription'), Listener()), WANTED)

    def test_a_live_listener_with_a_missing_event_fails_the_case_as_before(self):
        self.assertEqual(steps.events(run(Fleet(), Listener()), WANTED),
                         ["events: no operation.updated matching [{'path': 'data.id', 'equals': 7}]"])

    def test_a_matched_event_passes_without_reading_the_listener_again(self):
        fleet = Fleet(captured=FRAME)
        self.assertEqual(steps.events(run(fleet, Listener()), WANTED), [])
        self.assertEqual(sum(command.startswith(f'cat {CAPTURE}.closed') for command in fleet.commands), 1)


if __name__ == '__main__':
    unittest.main()
