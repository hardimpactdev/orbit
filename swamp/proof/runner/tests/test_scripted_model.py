"""Unit tests for the scripted model provider of the task proofs and its `model_stub` step."""
import importlib.util
import json
import os
import shlex
import socketserver
import subprocess
import sys
import tempfile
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


def user(*texts):
    return {'role': 'user', 'content': [{'type': 'text', 'text': text} for text in texts]}


REMINDER = '<system-reminder>\nContext the agent adds; it names no rule. PROOF-EDIT-X\n</system-reminder>'


def context():
    """A contextual message as the agent sends it beside a prompt."""
    return user(REMINDER, '<system-reminder>More context.</system-reminder>')


def done():
    return {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]}


def tool_use(tool_id):
    return {'role': 'assistant', 'content': [{'type': 'tool_use', 'id': tool_id, 'name': 'Bash', 'input': {}}]}


def tool_result(tool_id, error=False):
    return {'role': 'user', 'content': [{'type': 'tool_result', 'tool_use_id': tool_id, 'content': 'ok',
                                         'is_error': error}]}


class DecideTest(unittest.TestCase):
    def test_first_prompt_runs_its_rule_with_the_first_run_id(self):
        body = {'tools': TOOLS, 'messages': [user(relayed('Task brief PROOF-EDIT-A'))]}
        self.assertEqual(model.decide(body, RULES),
                         ('tool', 'Bash', {'command': model.strict('edit a run:thread-7:1'), 'rule': 'edit-a'}))

    def test_every_call_runs_in_its_own_strict_bash(self):
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-A'))]}, RULES)
        self.assertEqual(shlex.split(call['command']),
                         ['bash', '-eu', '-o', 'pipefail', '-c', 'edit a run:thread-7:1'])

    def test_first_turn_and_reviewer_shapes_skip_contextual_messages(self):
        commit = 'c' * 40
        review = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', thread='rev-1')
        shapes = {
            'first turn, reminder after': ([user(relayed('PROOF-EDIT-A')), context()], 'edit-a', 'edit a run:thread-7:1'),
            'first turn, system message after': ([user(relayed('PROOF-EDIT-A')),
                                                  {'role': 'system', 'content': 'Context.'}],
                                                 'edit-a', 'edit a run:thread-7:1'),
            'first turn, reminder before and inside': ([context(), user(REMINDER, relayed('PROOF-EDIT-A'))],
                                                       'edit-a', 'edit a run:thread-7:1'),
            'reviewer': ([user(review), context()], 'review', f'review {commit} run:rev-1:1'),
        }
        for name, (messages, rule, script) in shapes.items():
            with self.subTest(name):
                self.assertEqual(model.decide({'tools': TOOLS, 'messages': messages}, RULES),
                                 ('tool', 'Bash', {'command': model.strict(script), 'rule': rule}))

    def test_resumed_turn_b_with_context_takes_the_second_run_id_and_closes_once(self):
        history = [user(relayed('PROOF-EDIT-A')), context(), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                   context(), done()]
        turn_b = history + [context(), user(relayed('PROOF-EDIT-B beside A')), context()]
        kind, _, call = model.decide({'tools': TOOLS, 'messages': turn_b}, RULES)
        self.assertEqual((kind, call), ('tool', {'command': model.strict('edit b run:thread-7:2'), 'rule': 'edit-b'}))
        closed = turn_b + [tool_use('toolu_proof_2'), tool_result('toolu_proof_2'), context()]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': closed}, RULES), ('text', 'Done.', None))
        answered = closed + [done(), context()]
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': answered}, RULES), ('text', 'OK.', None))
        # A context-only request after the first turn never replays edit A.
        self.assertEqual(model.decide({'tools': TOOLS, 'messages': history + [context()]}, RULES),
                         ('text', 'OK.', None))

    def test_a_value_that_is_not_plain_gets_no_call(self):
        for thread in ("t'1", 't$(x)', 't`x`'):
            with self.subTest(thread):
                body = {'tools': TOOLS, 'messages': [user(relayed('PROOF-EDIT-A', thread=thread))]}
                self.assertEqual(model.decide(body, RULES)[0], 'text')

    def test_follow_up_counts_the_relayed_prompts_of_its_thread(self):
        messages = [user(relayed('PROOF-EDIT-A')), tool_use('toolu_proof_1'), tool_result('toolu_proof_1'),
                    {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Done.'}]},
                    user('<system-reminder>not a relayed prompt</system-reminder>'),
                    user(relayed('PROOF-EDIT-B beside A'))]
        kind, tool, call = model.decide({'tools': TOOLS, 'messages': messages}, RULES)
        self.assertEqual((kind, call['rule'], call['command']),
                         ('tool', 'edit-b', model.strict('edit b run:thread-7:2')))

    def test_first_matching_rule_wins_and_named_groups_fill_in(self):
        commit = 'a' * 40
        prompt = relayed(f'Independently review checked commit {commit}. Task: PROOF-EDIT-A', thread='rev-1')
        _, _, call = model.decide({'tools': TOOLS, 'messages': [user(prompt)]}, RULES)
        self.assertEqual(call, {'command': model.strict(f'review {commit} run:rev-1:1'), 'rule': 'review'})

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
        self.assertIn('"hits": {"edit-a": 1, "edit-b": 0, "review": 0}', log)
        self.assertNotIn('PROOF-EDIT-A', log)

    def test_hit_map_needles_are_exact(self):
        state = model.State(RULES)
        server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), model.handler(state))
        server.daemon_threads = True
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        needle = '"hits": {"edit-a": 1, "edit-b": 1, "review": 1}'
        for hits, found in (((10, 1, 1), False), ((1, 11, 1), False), ((1, 1, 10), False), ((1, 1, 0), False),
                            ((1, 1, 1), True)):
            state.hits.update(zip(('edit-a', 'edit-b', 'review'), hits))
            with urllib.request.urlopen(f'http://127.0.0.1:{server.server_address[1]}/__stub/requests',
                                        timeout=5) as answer:
                self.assertEqual(needle in answer.read().decode(), found, hits)


def case_rules(name):
    import yaml
    data = yaml.safe_load((RUNNER_DIR.parent / 'task' / f'{name}.cases.yaml').read_text())
    return data, [item['model_stub']['rules'] for case in data['cases'] for item in case.get('setup') or []
                  if 'model_stub' in item]


def stub_checks(node):
    """Every `node_sh` that reads the provider's hit log under `node`."""
    if isinstance(node, dict):
        check = node.get('node_sh')
        if isinstance(check, dict) and '/__stub/requests' in str(check.get('cmd')):
            yield check
        for value in node.values():
            yield from stub_checks(value)
    elif isinstance(node, list):
        for value in node:
            yield from stub_checks(value)


class AgentShellTest(unittest.TestCase):
    """The case scripts run through the agent's real wrapper: `... && eval '<command>' && pwd -P >| <file>`.

    A hermetic Git checkout stands in for the task copy, a fake `~/.orbit/orbit-receipt` records receipts and a
    no-op `sleep` makes the release wait run out at once. Nothing leaves the temporary folder.
    """

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.repo = self.root / 'workspace'
        self.home = self.root / 'home'
        tools = self.root / 'bin'
        for path in (self.repo, self.home / '.orbit', tools):
            path.mkdir(parents=True)
        receipt = self.home / '.orbit' / 'orbit-receipt'
        receipt.write_text('#!/bin/sh\nset -e\nmkdir -p "$HOME/receipts"\ncat > "$HOME/receipts/$1.json"\n')
        (tools / 'sleep').write_text('#!/bin/sh\nexit 0\n')
        for path in (receipt, tools / 'sleep'):
            path.chmod(0o755)
        self.env = {'HOME': str(self.home), 'PATH': f"{tools}:{os.environ['PATH']}", 'LC_ALL': 'C',
                    'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1'}
        self.git('init', '-q')
        self.git('-c', 'user.name=Proof', '-c', 'user.email=proof@orbit.test', 'commit', '-q', '--allow-empty',
                 '-m', 'Synthetic base')
        _, sets = case_rules('finish')
        self.rules = [{**rule, 'run': rule['run'].replace('/srv/workspace', str(self.repo))} for rule in sets[0]]
        self.cwd_file = self.root / 'cwd'

    def git(self, *args):
        return subprocess.run(['git', *args], cwd=self.repo, env=self.env, check=True, capture_output=True,
                              text=True).stdout.strip()

    def head(self):
        return self.git('rev-parse', 'HEAD')

    def receipts(self):
        folder = self.home / 'receipts'
        return {p.stem: json.loads(p.read_text()) for p in folder.iterdir()} if folder.exists() else {}

    def wrapped(self, command):
        """Run `command` as the agent's shell tool does and return its exit status."""
        self.cwd_file.unlink(missing_ok=True)
        line = ("source /dev/null 2>/dev/null || true && { :; } >/dev/null 2>&1 || true && eval "
                f"{shlex.quote(command)} && pwd -P >| {shlex.quote(str(self.cwd_file))}")
        return subprocess.run(['bash', '-c', line], cwd=self.repo, env=self.env, capture_output=True,
                              timeout=60).returncode

    def call(self, prompt, thread='task-1', history=()):
        messages = [*history, user(relayed(prompt, thread=thread)), context()]
        kind, tool, call = model.decide({'tools': TOOLS, 'messages': messages}, self.rules)
        self.assertEqual((kind, tool), ('tool', 'Bash'))
        return call

    def assert_refused(self, call, base):
        self.assertNotEqual(self.wrapped(call['command']), 0)
        self.assertFalse(self.cwd_file.exists(), 'the wrapper went on as after a success')
        self.assertEqual(self.head(), base)
        self.assertEqual(self.receipts(), {})

    def release(self):
        (self.repo / '.git' / 'orbit-proof-release').touch()

    def test_release_timeout_commits_nothing_and_writes_no_receipt(self):
        call = self.call('PROOF-EDIT-A')
        self.assertEqual(call['rule'], 'edit-a')
        self.assert_refused(call, self.head())
        self.assertFalse((self.repo / 'public').exists())

    def test_the_same_timeout_without_strict_bash_would_deliver(self):
        """The control: the raw script inside the wrapper's AND-list ignores its `set -e` and writes a receipt."""
        raw = self.call('PROOF-EDIT-A')['command']
        script = shlex.split(raw)[-1]
        self.assertEqual(self.wrapped(script), 0)
        self.assertEqual(len(self.receipts()), 1)

    def test_edit_b_without_marker_a_commits_nothing(self):
        call = self.call('PROOF-EDIT-B')
        self.assertEqual(call['rule'], 'edit-b')
        self.assert_refused(call, self.head())

    def test_review_of_a_commit_without_marker_b_approves_nothing(self):
        self.release()
        self.assertEqual(self.wrapped(self.call('PROOF-EDIT-A')['command']), 0)
        candidate_a = self.head()
        self.home.joinpath('receipts').rename(self.root / 'turn-receipts')
        review = self.call(f'Independently review checked commit {candidate_a}. Task: PROOF-EDIT-A', thread='rev-1')
        self.assertEqual(review['rule'], 'review')
        self.assert_refused(review, candidate_a)

    def test_valid_a_then_b_and_an_independent_approval_of_the_exact_candidate(self):
        self.release()
        base = self.head()
        first = self.call('Task brief PROOF-EDIT-A')
        self.assertEqual(self.wrapped(first['command']), 0)
        self.assertTrue(self.cwd_file.exists())
        candidate_a = self.head()
        self.assertNotEqual(candidate_a, base)
        history = [user(relayed('Task brief PROOF-EDIT-A', thread='task-1')), context(), tool_use('toolu_proof_1'),
                   tool_result('toolu_proof_1'), done()]
        second = self.call('PROOF-EDIT-B beside A', history=history)
        self.assertEqual(second['rule'], 'edit-b')
        self.assertEqual(self.wrapped(second['command']), 0)
        candidate_b = self.head()
        self.assertEqual(self.git('rev-parse', 'HEAD~1'), candidate_a)
        page = self.git('show', f'{candidate_b}:public/orbit-proof.html')
        self.assertIn('orbit-proof-marker-A', page)
        self.assertIn('orbit-proof-marker-B', page)
        review = self.call(f'Independently review checked commit {candidate_b}. Task: PROOF-EDIT-A', thread='rev-1')
        self.assertEqual(review['rule'], 'review')
        self.assertEqual(self.wrapped(review['command']), 0)
        self.assertEqual(self.head(), candidate_b)
        receipts = self.receipts()
        self.assertEqual(set(receipts), {'run:task-1:1', 'run:task-1:2', 'run:rev-1:1'})
        self.assertEqual(receipts['run:task-1:1']['candidate_commit'], candidate_a)
        self.assertEqual(receipts['run:task-1:2']['candidate_commit'], candidate_b)
        approval = receipts['run:rev-1:1']
        self.assertEqual((approval['verdict'], approval['commit'], approval['blocking_findings']),
                         ('approved', candidate_b, []))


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
        for name in ('turn', 'finish'):
            _, found = case_rules(name)
            self.assertTrue(found, name)
            for rules in found:
                self.assertEqual(step.rule_problems(rules), [], name)

    def test_every_hit_check_names_the_whole_hit_map(self):
        for name in ('turn', 'finish'):
            data, found = case_rules(name)
            checks = list(stub_checks(data))
            self.assertEqual(len(found), 1, name)
            self.assertEqual(len(checks), 1, name)
            exact = '"hits": ' + json.dumps({rule['id']: 1 for rule in found[0]}, sort_keys=True)
            self.assertEqual(checks[0].get('contains'), [exact], name)


if __name__ == '__main__':
    unittest.main()
