"""A container play that ends without its result says why, and a loaded Node gets time to open an SSH session.

docs/reference/development-containers.md#when-a-play-cannot-say-why-it-ended. The play is a small one with the real name and shape: one
play that addresses the Node, one that runs the phase in a block whose `rescue` writes `result.json`. A fake `ssh` stands in for an
sshd that does not answer, and the steps' own command line (`play_record.py -- timeout N ansible-playbook ...`) runs it.
"""
import configparser
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
ANSIBLE = ROOT / 'ansible'
WRAPPER = ANSIBLE / 'files/play_record.py'
COMMAND = shutil.which('ansible-playbook') or str(Path(sys.executable).parent / 'ansible-playbook')
NEEDS_ANSIBLE = unittest.skipUnless(shutil.which('ansible-playbook') or (Path(sys.executable).parent / 'ansible-playbook').exists(),
                                    'ansible-playbook is not installed')

spec = importlib.util.spec_from_file_location('play_record', WRAPPER)
play_record = importlib.util.module_from_spec(spec)
spec.loader.exec_module(play_record)

PLAYBOOK = """---
- name: Address the Node
  hosts: localhost
  connection: local
  gather_facts: false
  tasks:
    - name: Write a passed phase's result
      ansible.builtin.copy:
        content: "{{ checkpoint | to_json }}"
        dest: "{{ lookup('ansible.builtin.env', 'ORBIT_RUN') }}/result.json"
        mode: "0600"
      when: checkpoint is defined
    - ansible.builtin.add_host:
        name: node
        groups: [container_node]
        ansible_host: "{{ '127.0.0.1' if reachable | bool else '192.0.2.1' }}"
        ansible_connection: "{{ 'local' if reachable | bool else 'ssh' }}"
        ansible_user: orbit
        ansible_ssh_private_key_file: /dev/null
        ansible_python_interpreter: "{{ ansible_playbook_python }}"

- name: Run the phases
  hosts: container_node
  gather_facts: false
  tasks:
    - block:
        - name: Run the first phase
          ansible.builtin.command: "{{ phase_command | default('true') }}"
      rescue:
        - name: Write the failure
          ansible.builtin.copy:
            content: '{"error_code": "instance.container_start_failed", "detail": "the phase failed"}'
            dest: "{{ lookup('ansible.builtin.env', 'ORBIT_RUN') }}/result.json"
            mode: "0600"
          delegate_to: localhost
          vars: { ansible_connection: local }
    - name: Check after the phases
      ansible.builtin.fail:
        msg: "{{ outside_failure }}"
      when: outside_failure | default('') != ''
      no_log: "{{ hide | default(false) | bool }}"
"""

FAKE_SSH = """#!/bin/sh
echo "$@" >> "$FAKE_SSH_LOG"
echo "ssh: connect to host 192.0.2.1 port 22: Connection timed out during banner exchange" >&2
exit 255
"""

YAML_UNREACHABLE = """TASK [Run the first phase] *****************************************************
fatal: [node]: UNREACHABLE! => changed=false
  msg: 'Failed to connect to the host via ssh: ssh: connect to host 192.0.2.1 port 22: Connection timed out during banner exchange'
  unreachable: true

PLAY RECAP *********************************************************************
"""

JSON_UNREACHABLE = ('TASK [Start the units] *****\nfatal: [node]: UNREACHABLE! => {"changed": false, "msg": "Failed to connect to the host via ssh: '
                    'Permission denied (publickey).", "unreachable": true}\n\nPLAY RECAP ****\n')


class PlayFailureRecordTest(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for name in ('bin', 'run', 'play'):
            (self.work / name).mkdir()
        shutil.copy(ANSIBLE / 'ansible.cfg', self.work / 'play/ansible.cfg')
        (self.work / 'bin/ssh').write_text(FAKE_SSH)
        (self.work / 'bin/ssh').chmod(0o755)
        self.log = self.work / 'ssh.log'

    def play(self, name='instance-container.yml', reachable=False, env=None, bound=120, **extra):
        """Runs the play as a step does, through the recorder; returns the exit code, its output and its error output."""
        (self.work / 'play' / name).write_text(PLAYBOOK)
        child = {**os.environ, 'PATH': f'{self.work}/bin:{os.environ["PATH"]}', 'ANSIBLE_CONFIG': str(self.work / 'play/ansible.cfg'),
                 'ANSIBLE_HOME': str(self.work / 'home'), 'ANSIBLE_LOCAL_TEMP': str(self.work / 'tmp'), 'FAKE_SSH_LOG': str(self.log),
                 'ORBIT_RUN': str(self.work / 'run'), 'ANSIBLE_NOCOLOR': '1', **(env or {})}
        for key in [key for key, value in child.items() if value is None]:
            del child[key]
        run = subprocess.run([sys.executable, '-I', str(WRAPPER), '--', 'timeout', str(bound), COMMAND, '-i', 'localhost,', '-c', 'local',
                              '-e', json.dumps({'reachable': reachable, **extra}), str(self.work / 'play' / name)],
                             env=child, capture_output=True, text=True, timeout=120)
        return run.returncode, run.stdout, run.stderr

    @property
    def result(self):
        path = self.work / 'run/result.json'
        return json.loads(path.read_text()) if path.exists() else None

    @NEEDS_ANSIBLE
    def test_an_unreachable_node_ends_with_exit_4_and_leaves_its_reason_in_the_result(self):
        code, out, err = self.play()
        self.assertEqual(4, code, out + err)
        result = self.result
        self.assertEqual('instance.host_unavailable', result['error_code'])
        self.assertIn('Ansible could not reach node (exit 4)', result['detail'])
        self.assertIn('Run the first phase', result['detail'])
        self.assertIn('Connection timed out during banner exchange', result['detail'])
        self.assertEqual(0o600, (self.work / 'run/result.json').stat().st_mode & 0o777)
        self.assertEqual([], list((self.work / 'run').glob('.result.json.*')))

    @NEEDS_ANSIBLE
    def test_the_output_and_the_exit_code_pass_through_unchanged(self):
        code, out, err = self.play()
        self.assertEqual(4, code)
        self.assertIn('PLAY RECAP', out)
        self.assertIn('UNREACHABLE', out + err)
        code, out, _ = self.play(reachable=True)
        self.assertEqual(0, code)
        self.assertIn('PLAY RECAP', out)

    @NEEDS_ANSIBLE
    def test_an_older_result_of_an_earlier_step_does_not_hide_the_failure_and_keeps_its_other_fields(self):
        (self.work / 'run/result.json').write_text('{"commit": "abc", "phases_passed": ["start"], "detail": "an old detail"}')
        old = (self.work / 'run/result.json').stat().st_mtime - 3600
        os.utime(self.work / 'run/result.json', (old, old))
        code, *_ = self.play()
        self.assertEqual(4, code)
        result = self.result
        self.assertEqual('instance.host_unavailable', result['error_code'])
        self.assertNotIn('old detail', result['detail'])
        self.assertEqual(['start'], result['phases_passed'])

    @NEEDS_ANSIBLE
    def test_a_failure_that_no_step_rewrote_is_left_as_it_is_whoever_could_not_reach_the_node(self):
        # A step that runs after a failure (`stop`, a restore) and cannot reach the Node does not replace the failure it follows.
        earlier = '{"error_code": "instance.container_checkout_failed", "detail": "The checkout failed."}'
        (self.work / 'run/result.json').write_text(earlier)
        code, *_ = self.play()
        self.assertEqual(4, code)
        self.assertEqual(json.loads(earlier), self.result)

    @NEEDS_ANSIBLE
    def test_a_result_written_a_moment_before_by_the_step_before_does_not_hide_the_failure(self):
        # `fleet_check && fleet_resume`: the first play wrote its result a moment ago, and the second cannot reach the Node. The file is
        # not this run's, however new it is, so the failure is written over what it said, keeping the phases that passed.
        (self.work / 'run/result.json').write_text('{"commit": "abc", "phases_passed": ["fleet_check"]}')
        code, *_ = self.play()
        self.assertEqual(4, code)
        result = self.result
        self.assertEqual('instance.host_unavailable', result['error_code'])
        self.assertEqual(['fleet_check'], result['phases_passed'])
        self.assertIn('Ansible could not reach node (exit 4)', result['detail'])

    @NEEDS_ANSIBLE
    def test_a_failure_that_the_play_wrote_again_with_the_same_bytes_stays_the_plays_own(self):
        before = '{"error_code": "instance.container_start_failed", "detail": "the phase failed"}'
        (self.work / 'run/result.json').write_text(before)
        code, out, err = self.play(reachable=True, phase_command='false', outside_failure='the check found a drift')
        self.assertEqual(2, code, out + err)
        # The rescue wrote the same bytes, which Ansible's `copy` leaves alone: the file is as it was, and it is the play's own failure.
        self.assertEqual(json.loads(before), self.result)

    @NEEDS_ANSIBLE
    def test_a_failed_restore_step_keeps_the_deployments_failure_and_adds_its_own_text_as_restore_failure(self):
        (self.work / 'run/failed.json').write_text('{"error_code": "deployment.branch_diverged", "detail": "The branch diverged.", "executor": {"status": "done"}}')
        (self.work / 'run/result.json').write_text('{"error_code": "deployment.branch_diverged", "detail": "The branch diverged."}')
        code, *_ = self.play()
        self.assertEqual(4, code)
        result = self.result
        self.assertEqual('deployment.branch_diverged', result['error_code'])
        self.assertEqual('The branch diverged.', result['detail'])
        self.assertEqual({'status': 'done'}, result['executor'])
        self.assertIn('Ansible could not reach node (exit 4)', result['restore_failure'])
        self.assertNotIn('instance.host_unavailable', json.dumps(result))

    @NEEDS_ANSIBLE
    def test_a_checkpoint_a_passed_phase_wrote_before_the_node_went_away_gets_the_failure_and_keeps_its_phases(self):
        # `start,probe` in one play: `start` passed and wrote its result, then `probe` could not reach the Node.
        receipt = {'status': 'done', 'action': 'wake'}
        code, out, err = self.play(checkpoint={'commit': 'abc', 'phases_passed': ['start'], 'executor': receipt})
        self.assertEqual(4, code, out + err)
        result = self.result
        self.assertEqual('instance.host_unavailable', result['error_code'])
        self.assertIn('Ansible could not reach node (exit 4)', result['detail'])
        self.assertIn('Connection timed out during banner exchange', result['detail'])
        self.assertEqual(['start'], result['phases_passed'])
        self.assertEqual('abc', result['commit'])
        self.assertEqual(receipt, result['executor'])

    @NEEDS_ANSIBLE
    def test_a_restore_step_whose_play_wrote_its_own_failure_keeps_the_deployments_failure_with_that_text(self):
        (self.work / 'run/failed.json').write_text('{"error_code": "deployment.branch_diverged", "detail": "The branch diverged.", "executor": {"status": "done"}}')
        (self.work / 'run/result.json').write_text('{"error_code": "deployment.branch_diverged", "detail": "The branch diverged."}')
        code, out, err = self.play(reachable=True, phase_command='false', outside_failure='stop')
        self.assertEqual(2, code, out + err)
        self.assertEqual({'error_code': 'deployment.branch_diverged', 'detail': 'The branch diverged.', 'executor': {'status': 'done'},
                          'restore_failure': 'the phase failed'}, self.result)

    @NEEDS_ANSIBLE
    def test_a_restore_step_that_signed_an_order_before_the_node_went_away_adds_its_receipt_to_a_failure_without_one(self):
        (self.work / 'run/failed.json').write_text('{"error_code": "deployment.branch_diverged", "detail": "The branch diverged."}')
        receipt = {'status': 'done', 'action': 'wake'}
        code, *_ = self.play(checkpoint={'commit': 'abc', 'executor': receipt})
        self.assertEqual(4, code)
        result = self.result
        self.assertEqual(('deployment.branch_diverged', 'The branch diverged.', receipt), (result['error_code'], result['detail'], result['executor']))
        self.assertIn('Ansible could not reach node (exit 4)', result['restore_failure'])

    @NEEDS_ANSIBLE
    def test_a_failed_json_that_is_not_an_object_is_no_restore(self):
        (self.work / 'run/failed.json').write_text('not json')
        code, *_ = self.play()
        self.assertEqual(4, code)
        self.assertEqual('instance.host_unavailable', self.result['error_code'])
        self.assertNotIn('restore_failure', self.result)

    @NEEDS_ANSIBLE
    def test_a_failed_task_that_the_play_rescued_keeps_the_result_of_its_rescue(self):
        code, out, err = self.play(reachable=True, phase_command='false')
        self.assertEqual({'error_code': 'instance.container_start_failed', 'detail': 'the phase failed'}, self.result, out + err)

    @NEEDS_ANSIBLE
    def test_a_failure_that_nothing_rescued_leaves_its_task_and_the_end_of_the_output_but_no_code(self):
        code, out, err = self.play(reachable=True, outside_failure='the check found a drift')
        self.assertEqual(2, code, out + err)
        result = self.result
        self.assertNotIn('error_code', result)
        self.assertEqual('Ansible exited 2 at the task "Check after the phases" on node without writing a result: the check found a drift', result['detail'])

    @NEEDS_ANSIBLE
    def test_a_run_that_succeeds_writes_nothing(self):
        code, out, err = self.play(reachable=True)
        self.assertEqual(0, code, out + err)
        self.assertIsNone(self.result)

    @NEEDS_ANSIBLE
    def test_another_play_or_no_run_folder_writes_nothing(self):
        code, *_ = self.play(name='operation-instance-create.yml')
        self.assertEqual(4, code)
        self.assertIsNone(self.result)
        code, *_ = self.play(env={'ORBIT_RUN': None})
        self.assertEqual(4, code)
        self.assertIsNone(self.result)

    @NEEDS_ANSIBLE
    def test_a_task_that_hides_its_output_keeps_it_out_of_the_detail(self):
        code, out, err = self.play(reachable=True, outside_failure='secret-token-1234', hide=True)
        self.assertEqual(2, code, out + err)
        self.assertNotIn('secret-token-1234', json.dumps(self.result))

    def test_a_play_stopped_at_its_time_limit_says_so_with_its_last_task(self):
        # The real `timeout` ends a command that has printed its task banner and then waits; the name is the playbook's.
        started = time.monotonic()
        env = {**os.environ, 'ORBIT_RUN': str(self.work / 'run')}
        run = subprocess.run([sys.executable, '-I', str(WRAPPER), '--', 'timeout', '2', 'sh', '-c',
                              'echo "TASK [Run the first phase] ****"; sleep 60', 'sh', 'play/instance-container.yml'], env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(124, run.returncode)
        self.assertLess(time.monotonic() - started, 30)
        self.assertEqual('TASK [Run the first phase] ****\n', run.stdout)
        self.assertEqual({'detail': 'The play was stopped at its time limit at the task "Run the first phase".'}, self.result)

    @NEEDS_ANSIBLE
    def test_the_ssh_connect_timeout_is_the_shipped_one_and_a_step_may_set_a_longer_one(self):
        self.play()
        self.assertIn('ConnectTimeout=25', self.log.read_text())
        self.log.unlink()
        self.play(env={'ANSIBLE_TIMEOUT': '60'})
        self.assertIn('ConnectTimeout=60', self.log.read_text())
        self.assertNotIn('ConnectTimeout=10', self.log.read_text())

    def test_the_message_of_an_unreachable_host_is_read_in_both_result_formats(self):
        self.assertEqual(('node', 'Failed to connect to the host via ssh: ssh: connect to host 192.0.2.1 port 22: Connection timed out during banner exchange'),
                         play_record.unreachable(YAML_UNREACHABLE))
        self.assertEqual(('node', 'Failed to connect to the host via ssh: Permission denied (publickey).'), play_record.unreachable(JSON_UNREACHABLE))
        self.assertIsNone(play_record.unreachable('TASK [x] ***\nok: [node]\n'))
        self.assertEqual(('node', 'the check found a drift'), play_record.failed('fatal: [node]: FAILED! => {"changed": false, "msg": "the check found a drift"}\n\nPLAY RECAP\n'))
        self.assertEqual(('node', 'it broke'), play_record.failed("fatal: [node]: FAILED! => changed=false\n  msg: it broke\n\nPLAY RECAP\n"))
        self.assertEqual('Run the first phase', play_record.last_task(YAML_UNREACHABLE))
        self.assertIsNone(play_record.last_task('no tasks'))

    def test_a_block_scalar_message_is_read_as_its_text_and_not_as_its_indicator(self):
        for indicator in ['|-', '|', '>-', '>', '|2-', '>+']:
            for marker, extract in [('UNREACHABLE', play_record.unreachable), ('FAILED', play_record.failed)]:
                with self.subTest(indicator=indicator, marker=marker):
                    output = (f'TASK [Start the units] ****\nfatal: [node]: {marker}! => changed=false\n  msg: {indicator}\n'
                              '    Failed to connect to the host via ssh: ssh: connect to host 192.0.2.1 port 22:\n'
                              '    Connection timed out during banner exchange\n  unreachable: true\n\nPLAY RECAP ****\n')
                    self.assertEqual(('node', 'Failed to connect to the host via ssh: ssh: connect to host 192.0.2.1 port 22: Connection timed out during banner exchange'),
                                     extract(output))

    def test_a_wrapped_plain_or_quoted_message_and_the_keys_after_it_are_read_right(self):
        wrapped = 'fatal: [node]: FAILED! => changed=false\n  msg: The drift check found\n    two containers\n  rc: 2\n'
        self.assertEqual(('node', 'The drift check found two containers'), play_record.failed(wrapped))
        single = "fatal: [node]: FAILED! => changed=false\n  msg: 'It''s a long message that wraps\n    onto a second line'\n  rc: 2\n"
        self.assertEqual(('node', "It's a long message that wraps onto a second line"), play_record.failed(single))
        double = 'fatal: [node]: FAILED! => changed=false\n  msg: "Said \\"no\\" twice"\n  rc: 2\n'
        self.assertEqual(('node', 'Said "no" twice'), play_record.failed(double))
        # A key before the message, and a block scalar that ends at the next key.
        keyed = 'fatal: [node]: FAILED! => changed=false\n  cmd: ls\n  msg: |-\n    first\n    second\n  stderr: ignored\n'
        self.assertEqual(('node', 'first second'), play_record.failed(keyed))
        self.assertEqual(('node', 'no message'), play_record.failed('fatal: [node]: FAILED! => changed=false\n  rc: 2\n'))

    def test_a_json_message_is_unescaped(self):
        self.assertEqual(('node', 'line one line two "quoted"'),
                         play_record.failed('fatal: [node]: FAILED! => {"changed": false, "msg": "line one\\nline two \\"quoted\\""}\n'))

    def test_a_detail_is_one_clean_line_within_the_limit(self):
        detail = play_record.detail(['x'], 4, 'TASK [t] ***\nfatal: [h]: UNREACHABLE! => {"msg": "' + 'a\\n' * 900 + '"}\n', '')
        self.assertLessEqual(len(detail['detail']), play_record.DETAIL_LIMIT)
        self.assertNotIn('\n', detail['detail'])

    def test_the_recorder_refuses_no_command_and_returns_the_exit_code_of_a_plain_command(self):
        self.assertEqual(2, subprocess.run([sys.executable, '-I', str(WRAPPER)], capture_output=True).returncode)
        self.assertEqual(7, subprocess.run([sys.executable, '-I', str(WRAPPER), '--', 'sh', '-c', 'echo out; echo err >&2; exit 7'], capture_output=True).returncode)
        run = subprocess.run([sys.executable, '-I', str(WRAPPER), 'sh', '-c', 'echo out; echo err >&2'], capture_output=True, text=True)
        self.assertEqual(('out\n', 'err\n', 0), (run.stdout, run.stderr, run.returncode))


class ConnectionTimeoutRulesTest(unittest.TestCase):
    """The shipped settings reach every step that runs a play, and the timeout fits under the steps' own bounds."""

    @staticmethod
    def steps():
        def walk(node):
            if isinstance(node, dict):
                if isinstance(node.get('run'), str) and 'ansible-playbook' in node['run']:
                    yield node
                for value in node.values():
                    yield from walk(value)
            elif isinstance(node, list):
                for value in node:
                    yield from walk(value)

        for path in sorted((ROOT / 'workflows').glob('*.yaml')):
            for step in walk(yaml.safe_load(path.read_text())):
                yield path.name, step

    def config(self):
        parser = configparser.ConfigParser()
        parser.read(ANSIBLE / 'ansible.cfg')
        return parser

    def test_the_shipped_config_sets_a_connect_timeout_above_the_default(self):
        self.assertGreater(int(self.config()['defaults']['timeout']), 10)

    def test_the_recorder_is_shipped(self):
        self.assertIn('  - ansible/files/play_record.py', (ROOT / 'manifest.yaml').read_text().splitlines())

    def test_every_step_that_runs_the_container_play_runs_it_through_the_recorder(self):
        recorder = '/opt/orbit/ansible/venv/bin/python -I "$ORBIT_ANSIBLE/files/play_record.py" timeout '
        seen = 0
        for name, step in self.steps():
            if 'instance-container.yml' not in step['run']:
                continue
            seen += 1
            with self.subTest(workflow=name, run=step['run'][:70]):
                self.assertEqual(step['run'].count('ansible-playbook'), step['run'].count(recorder))
                self.assertTrue('ORBIT_ANSIBLE' in (step.get('env') or {}))
        self.assertGreaterEqual(seen, 28)

    def test_every_step_that_runs_a_play_uses_the_shipped_config(self):
        for name, step in self.steps():
            env = step.get('env') or {}
            with self.subTest(workflow=name, run=step['run'][:60]):
                self.assertTrue('ANSIBLE_CONFIG' in env or 'ANSIBLE_CONFIG=' in step['run'], 'the step reads no ansible.cfg')

    def test_the_connect_timeout_is_under_the_shortest_bound_of_a_step_that_takes_it_from_the_config(self):
        configured = int(self.config()['defaults']['timeout'])
        bounds = []
        for name, step in self.steps():
            bound = re.search(r'timeout (\d+) \S*ansible-playbook', step['run'])
            if bound and 'ANSIBLE_TIMEOUT' not in (step.get('env') or {}):
                bounds.append((int(bound.group(1)), name))
        self.assertTrue(bounds)
        self.assertLess(configured, min(bounds)[0], min(bounds))

    def test_a_step_that_sets_its_own_timeout_stays_under_its_bound(self):
        for name, step in self.steps():
            env = step.get('env') or {}
            bound = re.search(r'timeout (\d+) \S*ansible-playbook', step['run'])
            if 'ANSIBLE_TIMEOUT' in env and bound:
                with self.subTest(workflow=name):
                    self.assertLess(int(env['ANSIBLE_TIMEOUT']), int(bound.group(1)))

    def test_the_deployments_steps_give_a_loaded_node_a_minute(self):
        steps = [step for name, step in self.steps() if name == 'workflow-operation-instance-deploy-direct.yaml']
        self.assertEqual(7, len(steps))
        self.assertEqual({'60'}, {str(step['env']['ANSIBLE_TIMEOUT']) for step in steps})


if __name__ == '__main__':
    unittest.main()
