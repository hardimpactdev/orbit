"""Evaluate the shipped firewall comparisons with the pinned Ansible engine."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

TASKS = Path(__file__).resolve().parents[1] / 'ansible/tasks/firewall.yml'


class AnsibleFirewallTest(unittest.TestCase):
    def test_changed_shapes_and_order_select_only_owned_indices(self):
        tasks = yaml.safe_load(TASKS.read_text())
        comparison = [task for task in tasks if 'ansible.builtin.set_fact' in task]
        removal = next(task for task in tasks if task['name'] == 'Remove only changed or misplaced owned rules')
        commands = [
            ['ufw', 'allow', 'in', 'on', 'orbit', 'to', '10.231.0.11', 'comment', 'orbit:wireguard-members'],
            ['ufw', 'insert', '1', 'deny', 'in', 'on', 'orbit', 'proto', 'tcp', 'from', 'any', 'to',
             '10.231.0.11', 'port', '3000', 'comment', 'orbit:metrics-grafana-isolation'],
            ['ufw', 'insert', '1', 'allow', 'in', 'on', 'orbit', 'proto', 'tcp', 'from', '10.231.0.1', 'to',
             '10.231.0.11', 'port', '3000', 'comment', 'orbit:metrics-grafana-upstream'],
        ]
        allow = "ufw allow in on orbit from 10.231.0.1 to 10.231.0.11 port 3000 proto tcp comment 'orbit:metrics-grafana-upstream'"
        deny = "ufw deny in on orbit to 10.231.0.11 port 3000 proto tcp comment 'orbit:metrics-grafana-isolation'"
        cases = [
            ('unchanged', [allow, deny], ['upstream', 'isolation', 'unrelated', 'members'], []),
            ('wrong port', [allow, deny.replace('3000', '3001')], ['upstream', 'isolation', 'unrelated', 'members'], [2, 1]),
            ('reversed pair', [allow, deny], ['isolation', 'upstream', 'unrelated', 'members'], [2, 1]),
            ('below trust', [allow, deny], ['members', 'unrelated', 'upstream', 'isolation'], [4, 3]),
        ]
        plays = []
        for name, added, ordered, expected in cases:
            comments = {'upstream': 'metrics-grafana-upstream', 'isolation': 'metrics-grafana-isolation',
                        'members': 'wireguard-members', 'unrelated': 'unrelated-rule'}
            numbered = '\n'.join(f'[ {index}] rule # orbit:{comments[item]}' for index, item in enumerate(ordered, 1))
            plays.append({
                'name': name, 'hosts': 'localhost', 'gather_facts': False,
                'vars': {'firewall_commands': commands, 'intent': {'firewall': {'desired': commands}},
                         'firewall_added': {'stdout_lines': added}, 'firewall_numbered': {'stdout': numbered},
                         'expected_indices': expected},
                'tasks': [*comparison,
                          {'ansible.builtin.set_fact': {'repair_rows': removal['loop']}},
                          {'ansible.builtin.assert': {"that": "repair_rows | map('first') | map('int') | list == expected_indices"}}],
            })
        with tempfile.TemporaryDirectory() as directory:
            playbook = Path(directory) / 'comparison.yml'
            playbook.write_text(json.dumps(plays))
            config = Path(directory) / 'ansible.cfg'
            config.write_text('[defaults]\n')
            result = subprocess.run(
                [str(Path(sys.executable).with_name('ansible-playbook')), '-i', 'localhost,', '-c', 'local', str(playbook)],
                capture_output=True, text=True, check=False,
                env={**os.environ, 'ANSIBLE_CONFIG': str(config), 'ANSIBLE_NOCOLOR': '1'},
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_node_allows_move_with_their_pair_and_strays_go(self):
        tasks = yaml.safe_load(TASKS.read_text())
        comparison = [task for task in tasks if 'ansible.builtin.set_fact' in task]
        removal = next(task for task in tasks if task['name'] == 'Remove only changed or misplaced owned rules')
        guard = ['in', 'on', 'orbit', 'proto', 'tcp']
        commands = [
            ['ufw', 'allow', 'in', 'on', 'orbit', 'to', '10.44.0.3', 'comment', 'orbit:wireguard-members'],
            ['ufw', 'insert', '1', 'deny', *guard, 'from', 'any', 'to', '10.44.0.3', 'port', '8318', 'comment', 'orbit:ai-router-task-guard-deny'],
            ['ufw', 'insert', '1', 'allow', *guard, 'from', '10.44.0.128/25', 'to', '10.44.0.3', 'port', '8318', 'comment', 'orbit:ai-router-task-guard'],
            ['ufw', 'insert', '1', 'allow', *guard, 'from', '10.44.0.7', 'to', '10.44.0.3', 'port', '8318', 'comment', 'orbit:ai-router-task-guard-node-7'],
        ]
        added = [
            "ufw allow in on orbit from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment 'orbit:ai-router-task-guard'",
            "ufw deny in on orbit to 10.44.0.3 port 8318 proto tcp comment 'orbit:ai-router-task-guard-deny'",
            "ufw allow in on orbit from 10.44.0.7 to 10.44.0.3 port 8318 proto tcp comment 'orbit:ai-router-task-guard-node-7'",
        ]
        comments = {'allow': 'ai-router-task-guard', 'deny': 'ai-router-task-guard-deny', 'node7': 'ai-router-task-guard-node-7',
                    'node9': 'ai-router-task-guard-node-9', 'members': 'wireguard-members'}
        cases = [
            ('in order', ['node7', 'allow', 'deny', 'members'], []),
            ('Node allow below the deny', ['allow', 'deny', 'node7', 'members'], [3, 2, 1]),
            ('pair re-placed with its Node allow', ['node7', 'deny', 'allow', 'members'], [3, 2, 1]),
            ('stray Node allow', ['node9', 'node7', 'allow', 'deny', 'members'], [1]),
        ]
        plays = []
        for name, ordered, expected in cases:
            numbered = '\n'.join(f'[ {index}] rule # orbit:{comments[item]}' for index, item in enumerate(ordered, 1))
            plays.append({
                'name': name, 'hosts': 'localhost', 'gather_facts': False,
                'vars': {'firewall_commands': commands, 'intent': {'firewall': {'desired': commands}},
                         'firewall_added': {'stdout_lines': added}, 'firewall_numbered': {'stdout': numbered},
                         'expected_indices': expected},
                'tasks': [*comparison,
                          {'ansible.builtin.set_fact': {'repair_rows': removal['loop']}},
                          {'ansible.builtin.assert': {"that": "repair_rows | map('first') | map('int') | list == expected_indices"}}],
            })
        with tempfile.TemporaryDirectory() as directory:
            playbook = Path(directory) / 'comparison.yml'
            playbook.write_text(json.dumps(plays))
            config = Path(directory) / 'ansible.cfg'
            config.write_text('[defaults]\n')
            result = subprocess.run(
                [str(Path(sys.executable).with_name('ansible-playbook')), '-i', 'localhost,', '-c', 'local', str(playbook)],
                capture_output=True, text=True, check=False,
                env={**os.environ, 'ANSIBLE_CONFIG': str(config), 'ANSIBLE_NOCOLOR': '1'},
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_removed_pair_takes_every_node_allow(self):
        tasks = yaml.safe_load(TASKS.read_text())
        comparison = [task for task in tasks if 'ansible.builtin.set_fact' in task]
        removal = next(task for task in tasks if task['name'] == 'Remove only changed or misplaced owned rules')
        guard = ['in', 'on', 'orbit', 'proto', 'tcp']
        commands = [
            ['ufw', 'allow', 'in', 'on', 'orbit', 'to', '10.44.0.3', 'comment', 'orbit:wireguard-members'],
            ['ufw', '--force', 'delete', 'allow', *guard, 'from', '10.44.0.128/25', 'to', '10.44.0.3', 'port', '8318', 'comment', 'orbit:ai-router-task-guard'],
            ['ufw', '--force', 'delete', 'deny', *guard, 'from', 'any', 'to', '10.44.0.3', 'port', '8318', 'comment', 'orbit:ai-router-task-guard-deny'],
        ]
        order = ['ai-router-task-guard-node-9', 'ai-router-task-guard-node-7', 'ai-router-task-guard', 'ai-router-task-guard-deny',
                 'wireguard-members']
        numbered = '\n'.join(f'[ {index}] rule # orbit:{comment}' for index, comment in enumerate(order, 1))
        plays = [{
            'name': 'removed pair', 'hosts': 'localhost', 'gather_facts': False,
            'vars': {'firewall_commands': commands, 'intent': {'firewall': {'desired': commands[:1]}},
                     'firewall_added': {'stdout_lines': [
                         "ufw allow in on orbit from 10.44.0.128/25 to 10.44.0.3 port 8318 proto tcp comment 'orbit:ai-router-task-guard'",
                         "ufw deny in on orbit to 10.44.0.3 port 8318 proto tcp comment 'orbit:ai-router-task-guard-deny'"]},
                     'firewall_numbered': {'stdout': numbered}, 'expected_indices': [2, 1]},
            'tasks': [*comparison,
                      {'ansible.builtin.set_fact': {'repair_rows': removal['loop']}},
                      {'ansible.builtin.assert': {"that": "repair_rows | map('first') | map('int') | list == expected_indices", 'fail_msg': '{{ repair_rows | to_json }}'}}],
        }]
        with tempfile.TemporaryDirectory() as directory:
            playbook = Path(directory) / 'comparison.yml'
            playbook.write_text(json.dumps(plays))
            config = Path(directory) / 'ansible.cfg'
            config.write_text('[defaults]\n')
            result = subprocess.run(
                [str(Path(sys.executable).with_name('ansible-playbook')), '-i', 'localhost,', '-c', 'local', str(playbook)],
                capture_output=True, text=True, check=False,
                env={**os.environ, 'ANSIBLE_CONFIG': str(config), 'ANSIBLE_NOCOLOR': '1'},
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


ROOT = Path(__file__).resolve().parents[2]
WRAPPER = ROOT / 'swamp/ansible/files/node-ufw.py'


class NodeUfwTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        package = self.root / 'package'
        package.write_text("""#!/usr/bin/python3
import fcntl, sys
from pathlib import Path
root = Path(__file__).parent
with (root / 'run' / 'lock').open() as other:
    try:
        fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        pass
    else:
        sys.exit('UFW was started without the Node lock')
if sys.argv[1:] == ['status', 'numbered']:
    print('[ 1] 3773/tcp ALLOW IN Anywhere #', 'replacement' if (root / 'shifted').exists() else 'sibling')
if '--dry-run' in sys.argv:
    print('Rules updated' if (root / 'missing').exists() else 'Skipping adding existing rule')
with (root / 'calls').open('a') as calls:
    print(' '.join(sys.argv[1:]), file=calls)
""")
        package.chmod(0o755)
        self.driver = self.root / 'driver.py'
        self.driver.write_text("import runpy, sys\nfrom pathlib import Path\nfrom unittest.mock import patch\n"
                               f"main = runpy.run_path({str(WRAPPER)!r})['main']\n"
                               f"main.__globals__.update(UFW={str(package)!r}, STATE=Path({str(self.root / 'run')!r}), "
                               f"BACKEND=Path({str(self.root / 'backend')!r}))\n"
                               "with patch('os.getuid', return_value=0): sys.exit(main(sys.argv[1:]))")

    def invoke(self, *args, **env):
        return subprocess.run([sys.executable, self.driver, *args], capture_output=True, text=True, timeout=5, check=False, env={**os.environ, **env})

    def test_every_privileged_ufw_call_and_its_readback_hold_the_same_lock(self):
        for args in [['status'], ['route', 'allow', '22'], ['insert', '1', 'deny', '22'], ['prepend', 'reject', '23'],
                     ['--force', 'route', 'delete', 'allow', '22'], ['--if-comment', 'sibling', '--force', 'delete', '1'],
                     ['reload'], ['--force', 'enable'], ['--dry-run', 'allow', '22']]:
            with self.subTest(args=args):
                result = self.invoke(*args)
                self.assertEqual(result.returncode, 0, result.stderr)
        calls = (self.root / 'calls').read_text().splitlines()
        for call in ['--dry-run route allow 22', '--dry-run deny 22', '--dry-run reject 23']:
            self.assertIn(call, calls)

    def test_an_nft_node_refuses_every_change_and_allows_reads(self):
        (self.root / 'backend').write_text('nft\n')
        for args in [['allow', '22'], ['--force', 'enable'], ['enable'], ['reload'], ['route', 'allow', '22'],
                     ['--force', 'delete', '1'], ['--if-comment', 'sibling', '--force', 'delete', '1'], ['disable']]:
            with self.subTest(args=args):
                result = self.invoke(*args)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('firewall.backend_nft', result.stderr)
        self.assertFalse((self.root / 'calls').exists(), 'the package never ran')
        for args in [['status', 'numbered'], ['show', 'added']]:
            with self.subTest(args=args):
                self.assertEqual(self.invoke(*args).returncode, 0)
        (self.root / 'backend').write_text('ufw\n')
        self.assertEqual(self.invoke('allow', '22').returncode, 0)

    def test_pinned_agent_requires_its_own_observation(self):
        agent = {'ORBIT_AGENT_SUPERVISED': '1', 'INVOCATION_ID': 'first-service'}
        self.assertNotEqual(self.invoke('--force', 'delete', '1', **agent).returncode, 0)
        self.assertEqual(self.invoke('status', 'numbered', **agent).returncode, 0)
        other = {**agent, 'INVOCATION_ID': 'second-service'}
        self.assertNotEqual(self.invoke('--force', 'delete', '1', **other).returncode, 0)
        result = self.invoke('--force', 'delete', '1', **agent)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / 'calls').read_text().splitlines(), ['status numbered', 'status numbered', '--force delete 1'])

    def test_pinned_agent_cannot_delete_a_number_that_changed_owner(self):
        agent = {'ORBIT_AGENT_SUPERVISED': '1', 'INVOCATION_ID': 'one-service'}
        self.assertEqual(self.invoke('status', 'numbered', **agent).returncode, 0)
        (self.root / 'shifted').touch()
        result = self.invoke('--force', 'delete', '1', **agent)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('rule number changed owner', result.stderr)
        self.assertEqual((self.root / 'calls').read_text().splitlines(), ['status numbered', 'status numbered'])

    def test_first_call_creates_private_lock_directory_and_rejects_an_unsafe_one(self):
        self.assertEqual(self.invoke('status').returncode, 0)
        directory = self.root / 'run'
        self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
        self.assertEqual((directory / 'lock').stat().st_mode & 0o777, 0o600)
        directory.chmod(0o777)
        result = self.invoke('status')
        self.assertIn('unsafe Node firewall directory', result.stderr)
        self.assertNotEqual(result.returncode, 0)

    def test_only_the_lock_wrapper_invokes_the_diverted_package(self):
        found = subprocess.check_output(['git', 'grep', '-lF', 'ufw.distrib', '--', 'apps/', 'swamp/', 'tools/', 'bin/'],
                                        cwd=ROOT, text=True).splitlines()
        self.assertEqual(set(found), {str(WRAPPER.relative_to(ROOT)), 'swamp/ansible/tasks/node-ufw.yml',
                                     str(Path(__file__).resolve().relative_to(ROOT))})

    def test_missing_saved_rule_fails_even_if_the_add_succeeded(self):
        (self.root / 'missing').touch()
        result = self.invoke('route', 'allow', '22')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('added rule missing from saved rules', result.stderr)

    def test_a_shifted_rule_number_keeps_its_new_owner(self):
        result = self.invoke('--if-comment', 'removed', '--force', 'delete', '1')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / 'calls').read_text(), 'status numbered\n')


if __name__ == '__main__':
    unittest.main()
