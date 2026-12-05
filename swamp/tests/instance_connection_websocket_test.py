"""env:sync reconciles the path to an attached websocket app and a clone's own-site rules in a running container
(instance-connection-environment.yml).

The two decision tasks run under the pinned Ansible with the plan and the container's current rules as facts: the egress rules the
ACL edit writes, and the UFW lines the run deletes. Database rules stay add-only; only the rule the plan names for the app stays.
"""
import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
PLAYBOOK = ROOT / 'swamp/ansible/instance-connection-environment.yml'
TASKS = ('Reconcile the described egress rules', 'Find the websocket firewall rules the plan no longer names')
DESCRIPTIONS = ['Orbit websocket app', 'Orbit own site', 'Orbit own development ports']
OWN_SITE = {'action': 'allow', 'destination': '10.253.0.1/32', 'protocol': 'tcp', 'destination_port': '443', 'state': 'enabled',
            'description': 'Orbit own site'}
OWN_DEV = {'action': 'allow', 'destination': '10.253.0.1/32', 'protocol': 'tcp', 'destination_port': '5173-5199',
           'state': 'enabled', 'description': 'Orbit own development ports'}
COMMENT = 'orbit:instance-7-websocket'
DATABASE = {'action': 'allow', 'destination': '10.44.0.7/32', 'protocol': 'tcp', 'destination_port': '3306', 'state': 'enabled'}
NODE_SERVICE = {'action': 'allow', 'destination': '10.44.0.3/32', 'protocol': 'tcp', 'destination_port': '6379', 'state': 'enabled',
                'description': 'Orbit Node service:6379'}


def websocket(host):
    return {'egress': {'action': 'allow', 'destination': f'{host}/32', 'protocol': 'tcp', 'destination_port': '8443', 'state': 'enabled',
                       'description': 'Orbit websocket app'},
            'bridge_endpoint': {'host': host, 'port': 8443, 'docker': False},
            'firewall': {'rule': 'allow', 'interface_in': 'orbitinst0', 'from_ip': '10.253.0.2', 'to_ip': host, 'to_port': '8443',
                         'proto': 'tcp', 'comment': COMMENT, 'route': 'yes', 'interface_out': 'orbit'}}


def ufw_line(host):
    return f"ufw route allow in on orbitinst0 out on orbit from 10.253.0.2 to {host} port 8443 proto tcp comment '{COMMENT}'"


class WebSocketReconcileTest(unittest.TestCase):
    def setUp(self):
        self.executable = shutil.which('ansible-playbook')
        self.assertIsNotNone(self.executable, 'Pinned Ansible is required')
        tasks = yaml.safe_load(PLAYBOOK.read_text())[1]['tasks'][0]['block']
        self.tasks = [next(task for task in tasks if task['name'] == name) for name in TASKS]

    def run_tasks(self, plan_websocket, egress, firewall_lines, missing=(), own=()):
        reconciled = ([] if plan_websocket is None else [plan_websocket['egress']]) + list(own)
        plan = {'websocket': plan_websocket, 'websocket_comment': COMMENT, 'reconciled': {'descriptions': DESCRIPTIONS, 'egress': reconciled}}
        with tempfile.TemporaryDirectory() as folder:
            out = Path(folder) / 'out.json'
            play = [{'hosts': 'localhost', 'connection': 'local', 'gather_facts': False, 'vars': {'plan': plan}, 'tasks': [
                {'name': 'Seed', 'ansible.builtin.set_fact': {'connection_acl': {'egress': egress}, 'connection_missing_egress': list(missing),
                                                               'connection_firewall': {'stdout_lines': firewall_lines}}},
                *self.tasks,
                {'name': 'Keep', 'ansible.builtin.copy': {'dest': str(out), 'content': '{{ {"egress": connection_egress, '
                 '"changed": connection_described_changed | bool, "stale": connection_stale_firewall} | to_json }}'}}]}]
            path = Path(folder) / 'play.yml'
            path.write_text(yaml.safe_dump(play))
            result = subprocess.run([self.executable, '-i', 'localhost,', str(path)], capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return json.loads(out.read_text())

    def test_an_attached_app_adds_its_rule_once_and_keeps_the_other_rules(self):
        added = self.run_tasks(websocket('10.44.0.3'), [DATABASE, NODE_SERVICE], [])
        self.assertTrue(added['changed'])
        self.assertEqual(added['egress'], [DATABASE, NODE_SERVICE, websocket('10.44.0.3')['egress']])
        self.assertEqual(added['stale'], [])
        again = self.run_tasks(websocket('10.44.0.3'), added['egress'], [ufw_line('10.44.0.3')])
        self.assertFalse(again['changed'])
        self.assertEqual(again['egress'], added['egress'])
        self.assertEqual(again['stale'], [])

    def test_a_removed_app_closes_the_path_and_keeps_every_other_rule(self):
        other = "ufw allow in on orbitinst0 from 10.253.0.2 to 10.44.0.7 port 3306 proto tcp comment 'orbit:instance-7-database'"
        removed = self.run_tasks(None, [DATABASE, websocket('10.44.0.3')['egress'], NODE_SERVICE], [other, ufw_line('10.44.0.3')])
        self.assertTrue(removed['changed'])
        self.assertEqual(removed['egress'], [DATABASE, NODE_SERVICE])
        self.assertEqual(removed['stale'], [ufw_line('10.44.0.3')])

    def test_a_moved_websocket_node_replaces_the_old_address(self):
        moved = self.run_tasks(websocket('10.44.0.20'), [websocket('10.44.0.3')['egress']], [ufw_line('10.44.0.3'), ufw_line('10.44.0.20')])
        self.assertTrue(moved['changed'])
        self.assertEqual(moved['egress'], [websocket('10.44.0.20')['egress']])
        self.assertEqual(moved['stale'], [ufw_line('10.44.0.3')])

    def test_a_clone_keeps_its_own_site_rules_and_loses_them_when_its_route_turns_public(self):
        added = self.run_tasks(None, [DATABASE], [], own=[OWN_SITE, OWN_DEV])
        self.assertTrue(added['changed'])
        self.assertEqual(added['egress'], [DATABASE, OWN_SITE, OWN_DEV])
        again = self.run_tasks(None, added['egress'], [], own=[OWN_SITE, OWN_DEV])
        self.assertFalse(again['changed'])
        public = self.run_tasks(None, added['egress'], [])
        self.assertTrue(public['changed'])
        self.assertEqual(public['egress'], [DATABASE])

    def test_an_instance_without_an_app_changes_nothing(self):
        plain = self.run_tasks(None, [DATABASE], [], missing=[])
        self.assertFalse(plain['changed'])
        self.assertEqual(plain['egress'], [DATABASE])
        self.assertEqual(plain['stale'], [])


class ComposedProxyWriteTest(unittest.TestCase):
    """The env:sync step hands the composed value to the one writer, instance_node_services.py `proxy`, and skips it at the base."""

    def run_step(self, proxy_environment):
        executable = shutil.which('ansible-playbook')
        self.assertIsNotNone(executable, 'Pinned Ansible is required')
        tasks = yaml.safe_load(PLAYBOOK.read_text())[1]['tasks'][0]['block']
        task = next(task for task in tasks if task['name'] == 'Write the composed proxy environment')
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            # The container's root shell, faked: it records the guest command and its stdin and answers as the writer does.
            fake = root / 'as-root'
            fake.write_text('#!/bin/sh\nprintf "%s\\0" "$@" > "$(dirname "$0")/argv"\ncat > "$(dirname "$0")/stdin"\necho \'{"changed": true}\'\n')
            fake.chmod(0o755)
            shutil.copyfile(ROOT / 'swamp/ansible/instance_node_services.py', root / 'instance_node_services.py')
            play = [{'hosts': 'localhost', 'connection': 'local', 'gather_facts': False,
                     'vars': {'plan': {'proxy_environment': proxy_environment}, 'as_root': [str(fake)]}, 'tasks': [task]}]
            path = root / 'play.yml'
            path.write_text(yaml.safe_dump(play))
            result = subprocess.run([executable, '-i', 'localhost,', str(path)], capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            written = (root / 'argv').exists()
            argv = (root / 'argv').read_text().split('\0')[:-1] if written else []
            return argv, json.loads((root / 'stdin').read_text()) if written else None, result.stdout

    def test_a_composed_value_goes_to_the_one_writer(self):
        value = {'NO_PROXY': 'localhost,reverb.orbit', 'no_proxy': 'localhost,reverb.orbit'}
        argv, stdin, output = self.run_step(value)
        # `timeout 30` runs the root shell, which runs the writer's script with the one command.
        self.assertEqual(argv[:2], ['python3', '-c'])
        self.assertIn('def write_proxy_environment', argv[2])
        self.assertEqual(argv[3:], ['proxy'])
        self.assertEqual(stdin, {'proxy_environment': value})
        self.assertIn('changed: [localhost]', output)

    def test_the_base_value_writes_nothing(self):
        argv, stdin, output = self.run_step(None)
        self.assertFalse(argv)
        self.assertIn('skipping: [localhost]', output)


class PrivateNamesWriteTest(unittest.TestCase):
    """env:sync writes the plan's private names through tasks/instance-private-names.yml, whose text comes from the one renderer,
    instance_node_services.py `hosts`, that the clone also runs before its copy's first start: both write the same bytes."""

    NAMES = ({'name': 'feature.tool.test', 'host': '10.253.0.1', 'port': 443},)

    def run_step(self, hosts, names):
        executable = shutil.which('ansible-playbook')
        self.assertIsNotNone(executable, 'Pinned Ansible is required')
        tasks = yaml.safe_load(PLAYBOOK.read_text())[1]['tasks'][0]['block']
        task = next(task for task in tasks if task['name'] == 'Write the private names of the access plan')
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            if hosts is not None:
                (root / 'hosts').write_text(hosts)
            # The container's root shell reads the fixture's hosts file; the file push records what it would write.
            (root / 'as-root').write_text('#!/bin/sh\nexec cat -- "$(dirname "$0")/hosts"\n')
            (root / 'incus').write_text('#!/bin/sh\nprintf "%s\\0" "$@" > "$(dirname "$0")/argv"\ncat > "$(dirname "$0")/pushed"\n')
            for name in ('as-root', 'incus'):
                (root / name).chmod(0o755)
            shutil.copyfile(ROOT / 'swamp/ansible/instance_node_services.py', root / 'instance_node_services.py')
            (root / 'tasks').symlink_to(ROOT / 'swamp/ansible/tasks')
            play = [{'hosts': 'localhost', 'connection': 'local', 'gather_facts': False,
                     'vars': {'plan': {'private_names': list(names)}, 'as_root': [str(root / 'as-root')],
                              'container': {'project': 'orbit-instances', 'name': 'instance-7'}},
                     'tasks': [{**task, 'vars': {**task['vars'], 'private_names_push': [str(root / 'incus'), '--project', 'orbit-instances']}}]}]
            path = root / 'play.yml'
            path.write_text(yaml.safe_dump(play))
            result = subprocess.run([executable, '-i', 'localhost,', str(path)], capture_output=True, text=True, timeout=60, check=False)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            pushed = (root / 'pushed').read_text() if (root / 'pushed').exists() else None
            argv = (root / 'argv').read_text().split('\0')[:-1] if pushed is not None else []
            return pushed, argv

    def rendered(self, hosts, names):
        result = subprocess.run(['python3', '-c', (ROOT / 'swamp/ansible/instance_node_services.py').read_text(), 'hosts'],
                                input=json.dumps({'hosts': hosts, 'private_names': names}), text=True, capture_output=True, check=True)
        return json.loads(result.stdout)['content']

    def test_the_names_go_in_with_the_one_renderers_bytes_and_an_unchanged_file_is_not_written(self):
        seed = '127.0.0.1 localhost\n# BEGIN Orbit private names\n10.44.0.3 reverb.orbit\n# END Orbit private names\n'
        pushed, argv = self.run_step(seed, self.NAMES)
        self.assertEqual(pushed, self.rendered(seed, self.NAMES))
        self.assertEqual(pushed, '127.0.0.1 localhost\n# BEGIN Orbit private names\n10.253.0.1 feature.tool.test\n# END Orbit private names\n')
        self.assertEqual(argv, ['--project', 'orbit-instances', 'file', 'push', '--uid', '0', '--gid', '0', '--mode', '0644', '-',
                                'instance-7/etc/hosts'])
        self.assertEqual(self.run_step(pushed, self.NAMES), (None, []))

    def test_no_name_drops_the_block_and_a_missing_file_with_no_name_stays_missing(self):
        pushed, _ = self.run_step('127.0.0.1 localhost\n# BEGIN Orbit private names\n10.1.1.9 a.test\n# END Orbit private names\n', [])
        self.assertEqual(pushed, '127.0.0.1 localhost\n')
        self.assertEqual(self.run_step(None, []), (None, []))


class NoKeyRunTest(unittest.TestCase):
    """A sync with no key to write, such as after a websocket app's remove, skips the key writer and reports unchanged."""

    def test_no_key_run_skips_the_writer_and_reports_unchanged(self):
        executable = shutil.which('ansible-playbook')
        self.assertIsNotNone(executable, 'Pinned Ansible is required')
        tasks = yaml.safe_load(PLAYBOOK.read_text())[1]['tasks'][0]['block']
        names = ('Write the connection keys', 'Require a safe key result', 'Keep only the public key result')
        selected = [next(task for task in tasks if task['name'] == name) for name in names]
        with tempfile.TemporaryDirectory() as folder:
            out = Path(folder) / 'out.json'
            play = [{'hosts': 'localhost', 'connection': 'local', 'gather_facts': False,
                     'vars': {'plan': {'keys': []}, 'container': {'project': 'p', 'name': 'c', 'environment_file': '/srv/workspace/.env'}},
                     'tasks': [*selected, {'name': 'Keep', 'ansible.builtin.copy': {'dest': str(out), 'content': '{{ connection_result | to_json }}'}}]}]
            path = Path(folder) / 'play.yml'
            path.write_text(yaml.safe_dump(play))
            result = subprocess.run([executable, '-i', 'localhost,', str(path)], capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(json.loads(out.read_text()), {'status': 'unchanged', 'written': [], 'added': [], 'kept': [], 'unchanged': [], 'removed': []})
            self.assertRegex(result.stdout, r'Write the connection keys\] \*+\nskipping')


if __name__ == '__main__':
    unittest.main()
