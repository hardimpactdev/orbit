"""Unit tests for the scripted model provider of the task proofs and its `model_stub` step."""
import importlib.util
import json
import socketserver
import sys
import threading
import unittest
import urllib.request
from pathlib import Path

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import steps  # noqa: E402,F401  (registers the steps)
from step_ops import scripted_model as step  # noqa: E402

SPEC = importlib.util.spec_from_file_location('scripted_model', step.SERVER)
model = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(model)

RULES = [
    {'id': 'review', 'when': r'Independently review checked commit (?P<commit>[0-9a-f]{40})',
     'run': 'review {{commit}} {{RUN_ID}}'},
    {'id': 'edit-b', 'when': 'PROOF-EDIT-B', 'run': 'edit b {{RUN_ID}}'},
    {'id': 'edit-a', 'when': 'PROOF-EDIT-A', 'run': 'edit a {{RUN_ID}}'},
]
TOOLS = [{'name': 'Read'}, {'name': 'Bash'}]


def relayed(text, thread='thread-7'):
    """A prompt as the Orbit relay sends it to Conn."""
    return (f'{text}\n\nFor the receipt, read the runId of this prompt with conn_thread_read on thread {thread}. '
            'Pass that runId to ~/.orbit/orbit-receipt.')


def user(text):
    return {'role': 'user', 'content': [{'type': 'text', 'text': text}]}


def tool_use(tool_id):
    return {'role': 'assistant', 'content': [{'type': 'tool_use', 'id': tool_id, 'name': 'Bash', 'input': {}}]}


def tool_result(tool_id, error=False):
    return {'role': 'user', 'content': [{'type': 'tool_result', 'tool_use_id': tool_id, 'content': 'ok',
                                         'is_error': error}]}


class DecideTest(unittest.TestCase):
    def test_first_prompt_runs_its_rule_with_the_first_run_id(self):
        body = {'tools': TOOLS, 'messages': [user(relayed('Task brief PROOF-EDIT-A'))]}
        self.assertEqual(model.decide(body, RULES),
                         ('tool', 'Bash', {'command': 'edit a run:thread-7:1', 'rule': 'edit-a'}))

    def test_follow_up_counts_the_relayed_prompts_of_its_thread(self):
        messages = [user(relayed('PROOF-EDIT-A')), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                    {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]},
                    user('<system-reminder>not a relayed prompt</system-reminder>'),
                    user(relayed('PROOF-EDIT-B beside A'))]
        kind, tool, call = model.decide({'tools': TOOLS, 'messages': messages}, RULES)
        self.assertEqual((kind, call['rule'], call['command']), ('tool', 'edit-b', 'edit b run:thread-7:2'))

    def test_first_matching_rule_wins_and_named_groups_fill_in(self):
        commit = 'a' * 40
        prompt = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', thread='rev-1')
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(prompt)]}, RULES)
        self.assertEqual(call, {'command': f'review {commit} run:rev-1:1', 'rule': 'review'})

    def test_a_tool_result_closes_the_turn_and_a_resumed_conversation_never_replays(self):
        messages = [user(relayed('PROOF-EDIT-A')), tool_use('toolu_proof_1'), tool_result('toolu_proof_1')]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': messages}, RULES), ('text', 'Done.', None))
        failed = messages[:2] + [tool_result('toolu_proof_1', error=True)]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': failed}, RULES)[1], 'The proof edit failed.')
        answered = messages + [{'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]}]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': answered}, RULES), ('text', 'OK.', None))

    def test_unscripted_requests_end_with_text(self):
        nudge = relayed('Your turn ended without a valid delivery receipt.')
        for body in ({'tools': TOOLS, 'messages': [user(nudge)]},
                     {'messages': [user(relayed('PROOF-EDIT-A'))]},
                     {'tools': TOOLS, 'messages': []}):
            self.assertEqual(model.decide(body, RULES)[0], 'text')

    def test_a_run_id_rule_without_a_relayed_thread_writes_no_receipt(self):
        kind, text, _ = model.decide({'tools': TOOLS, 'messages': [user('PROOF-EDIT-A')]}, RULES)
        self.assertEqual((kind, text), ('text', 'No Conn thread named in the prompt.'))

    def test_stream_events_carry_the_tool_input(self):
        reply = model.message({'model': 'claude-opus-5-5'}, 'tool', 'Bash', {'command': 'true', 'rule': 'x'})
        names = [name for name, _ in model.events(reply)]
        self.assertEqual(names, ['message_start', 'content_block_start', 'content_block_delta', 'content_block_stop',
                                 'message_delta', 'message_stop'])
        delta = dict(model.events(reply))['content_block_delta']['delta']
        self.assertEqual(json.loads(delta['partial_json'])['command'], 'true')
        self.assertEqual(reply['stop_reason'], 'tool_use')


class ServerTest(unittest.TestCase):
    def test_messages_stream_and_hits_over_http(self):
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(model.State(RULES)))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        base = f'http://127.0.0.1:{server.server_address[1]}'
        body = {'model': 'claude-opus-5-5', 'stream': True, 'tools': TOOLS,
                'messages': [user(relayed('PROOF-EDIT-A'))]}
        request = urllib.request.Request(base + '/v1/messages?beta=true', json.dumps(body).encode(),
                                         {'Content-Type': 'application/json'})
        with urllib.request.urlopen(request, timeout=5) as answer:
            self.assertEqual(answer.headers['Content-Type'], 'text/event-stream')
            text = answer.read().decode()
        self.assertIn('event: message_stop', text)
        self.assertIn('run:thread-7:1', text)
        with urllib.request.urlopen(base + '/__stub/requests', timeout=5) as answer:
            log = answer.read().decode()
        self.assertIn('"edit-a": 1', log)
        self.assertNotIn('PROOF-EDIT-A', log)


class RuleProblemsTest(unittest.TestCase):
    def test_accepts_the_proof_rules(self):
        self.assertEqual(step.rule_problems(RULES), [])

    def test_refuses_malformed_rules(self):
        self.assertTrue(step.rule_problems([]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': '(', 'run': 'true'}]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': 'x', 'run': ' '}]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': 'x', 'run': 'true'},
                                            {'id': 'a', 'when': 'y', 'run': 'true'}]))
        self.assertTrue(step.rule_problems([{'id': 'a', 'when': 'x'}]))

    def test_every_case_rule_set_is_valid(self):
        import yaml
        for name in ('turn', 'finish'):
            data = yaml.safe_load((RUNNER_DIR.parent / 'task' / f'{name}.cases.yaml').read_text())
            found = [item['model_stub']['rules'] for case in data['cases'] for item in case.get('setup') or []
                     if 'model_stub' in item]
            self.assertTrue(found, name)
            for rules in found:
                self.assertEqual(step.rule_problems(rules), [], name)


if __name__ == '__main__':
    unittest.main()
