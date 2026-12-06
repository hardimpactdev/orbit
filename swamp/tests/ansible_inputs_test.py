"""Check the private Ansible input contract without contacting Nodes."""
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
ANSIBLE = ROOT / 'swamp/ansible'
spec = importlib.util.spec_from_file_location('build_vars', ANSIBLE / 'build_vars.py')
builder = importlib.util.module_from_spec(spec)
spec.loader.exec_module(builder)


class AnsibleInputTest(unittest.TestCase):
    def test_admitted_identity_and_secret_file_custody(self):
        previous = os.umask(0o022)
        self.addCleanup(os.umask, previous)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            intent = {
                'node_id': 12,
                'ssh': {'identity_file': '/role/identity', 'target': {
                    'host': '192.0.2.12', 'port': 2222, 'user': 'orbit', 'host_keys': ['ssh-ed25519 pinned'],
                }},
                'publications': [], 'exporters': [], 'prometheus': None, 'runtime': {'analytics': None},
                'configuration': '{{ upstream_template }}', 'setting': 'on',
            }
            (folder / 'intent.json').write_text(json.dumps(intent))
            (folder / 'plans.json').write_text('{}')
            (folder / 'secret-metrics_password').write_text('private fixture value')
            builder.build(folder, 'node.role_add')
            host = json.loads((folder / 'inventory.yml').read_text())['all']['hosts']['n12']
            self.assertEqual(host['ansible_ssh_private_key_file'], '/role/identity')
            self.assertEqual(host['ansible_port'], 2222)
            self.assertEqual((folder / 'known_hosts').read_text(), '[192.0.2.12]:2222 ssh-ed25519 pinned\n')
            self.assertFalse((folder / 'secret-metrics_password').exists())
            text = (folder / 'vars.yml').read_text()
            self.assertIn('!unsafe "{{ upstream_template }}"', text)
            self.assertIn('"setting": "on"', text)
            self.assertIn('"metrics_password": "private fixture value"', text)
            for name in ['inventory.yml', 'vars.yml', 'known_hosts']:
                self.assertEqual((folder / name).stat().st_mode & 0o777, 0o600)

    def test_role_variables_keep_out_the_recorded_phase_digests(self):
        # docs/reference/node-provisioning.md#skip-a-phase-whose-input-did-not-change
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            intent = {'node_id': 12, 'ssh': {'identity_file': '/role/identity', 'target': {
                'host': '192.0.2.12', 'port': 22, 'user': 'orbit', 'host_keys': ['ssh-ed25519 pinned']}},
                'publications': [], 'exporters': [], 'prometheus': None, 'runtime': {'analytics': None},
                'recorded_digests': {'node': 'a' * 64}}
            (folder / 'intent.json').write_text(json.dumps(intent))
            (folder / 'plans.json').write_text('{}')
            builder.build(folder, 'node.role_converge')
            variables = yaml.safe_load((folder / 'vars.yml').read_text().replace('!unsafe ', ''))
            self.assertNotIn('recorded_digests', variables['intent'])
            self.assertIn('recorded_digests', json.loads((folder / 'intent.json').read_text()))

    def test_seed_listener_addresses_the_default_node_only_while_the_seed_has_a_sender(self):
        # docs/reference/node-provisioning.md#the-seed-listener: the play reads root's Incus client certificate on the default's Node.
        def inventory(seed):
            with tempfile.TemporaryDirectory() as directory:
                folder = Path(directory)
                intent = {
                    'node_id': 12, 'ssh': {'identity_file': '/role/identity', 'target': {
                        'host': '192.0.2.12', 'port': 22, 'user': 'orbit', 'host_keys': ['ssh-ed25519 ci']}},
                    'publications': [], 'exporters': [], 'prometheus': None,
                    'runtime': {'analytics': None, 'proof_seed': seed},
                }
                (folder / 'intent.json').write_text(json.dumps(intent))
                (folder / 'plans.json').write_text('{}')
                builder.build(folder, 'node.role_add')
                return json.loads((folder / 'inventory.yml').read_text())['all'], (folder / 'known_hosts').read_text()

        sender = {'node_id': 7, 'ssh': {'identity_file': '/role/identity', 'target': {
            'host': '192.0.2.7', 'port': 22, 'user': 'orbit', 'host_keys': ['ssh-ed25519 default']}}}
        seed = {'present': True, 'listen': '10.44.0.12:8444', 'trust': 'orbit-proof-seed', 'project': 'orbit-instances-nested', 'sender': sender}
        present, known = inventory(seed)
        self.assertEqual(present['children']['proof_seed_sender']['hosts'], {'n7': {}})
        self.assertEqual(present['hosts']['n7']['ansible_host'], '192.0.2.7')
        self.assertIn('192.0.2.7 ssh-ed25519 default', known)
        absent, _ = inventory({**seed, 'present': False, 'sender': None})
        self.assertEqual(absent['children']['proof_seed_sender']['hosts'], {})
        self.assertNotIn('n7', absent['hosts'])
        none, _ = inventory(None)
        self.assertEqual(none['children']['proof_seed_sender']['hosts'], {})

    def test_metrics_container_plan_preserves_the_admitted_state(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            service = {
                'name': 'prometheus', 'image': 'prometheus@sha256:pinned',
                'check': {'restart': 'unless-stopped', 'volumes': ['data:/data'], 'ports': []},
                'volume_args': ['volume', 'create', '--label', 'orbit.role=metrics', 'data'],
                'argv': ['docker', 'run', '--label', 'orbit.role=metrics', '--env', 'VALUE=a=b',
                         '--log-driver', 'json-file', '--log-opt', 'max-size=10m', '--network', 'host',
                         '--health-cmd', 'wget localhost:9090', '--health-start-period', '30s',
                         '--health-interval', '10s', '--health-retries', '3', '--',
                         'prometheus@sha256:pinned', '--config.file=/etc/prometheus.yml'],
            }
            intent = {
                'node_id': 12, 'ssh': {'identity_file': '/key', 'target': {
                    'host': '192.0.2.12', 'port': 22, 'user': 'orbit', 'host_keys': ['ssh-ed25519 pinned']}},
                'publications': [], 'exporters': [], 'prometheus': None,
                'runtime': {'analytics': None, 'metrics': {'plan': {'services': [service]}}},
            }
            (folder / 'intent.json').write_text(json.dumps(intent))
            (folder / 'plans.json').write_text('{}')
            builder.build(folder, 'node.role_add')
            container = json.loads((folder / 'vars.yml').read_text())['containers'][0]
            self.assertEqual(container['check'], service['check'])
            self.assertEqual(container['env'], {'VALUE': 'a=b'})
            self.assertEqual(container['labels'], {'orbit.role': 'metrics'})
            self.assertEqual(container['volume'], {'name': 'data', 'labels': {'orbit.role': 'metrics'}})
            self.assertEqual(container['command'], ['--config.file=/etc/prometheus.yml'])
            self.assertEqual(container['healthcheck']['retries'], 3)
            self.assertEqual(container['log_options'], {'max-size': '10m'})


class RoleAddPhasesTest(unittest.TestCase):
    def setUp(self):
        self.workflow = yaml.safe_load((ROOT / 'swamp/workflows/workflow-operation-node-role-add.yaml').read_text())
        self.jobs = {job['name']: job for job in self.workflow['jobs']}
        self.plays = yaml.safe_load((ANSIBLE / 'operation-node-role-add.yml').read_text())

    def test_every_ansible_step_sends_its_failed_task_to_stderr(self):
        # The Gateway reads a failed step's stderr for the Operation's detail; Ansible prints failures on stdout by default.
        steps = [step for job in self.workflow['jobs'] for step in job['steps']
                 if 'ansible-playbook' in str(step.get('task', {}).get('inputs', {}).get('run', ''))]
        self.assertGreater(len(steps), 10)
        for step in steps:
            self.assertEqual(step['task']['inputs']['env'].get('ANSIBLE_DISPLAY_FAILED_STDERR'), '1', step['name'])

    def test_every_task_file_the_role_add_play_reaches_ships_in_the_manifest(self):
        # The Node runs the extension's packaged copy, which holds only the files swamp/manifest.yaml names: a statically imported file
        # left out fails the whole playbook at load, so the first phase, Apply role prerequisites, fails before any task.
        shipped = set(yaml.safe_load((ROOT / 'swamp/manifest.yaml').read_text())['additionalFiles'])
        reference = re.compile(r'(?:import_tasks|include_tasks|file):\s*["\']?([\w./-]+\.ya?ml)\b')
        seen, todo = set(), [ANSIBLE / 'operation-node-role-add.yml']
        while todo:
            path = todo.pop()
            if path in seen:
                continue
            seen.add(path)
            for name in reference.findall(path.read_text()):
                # Ansible looks next to the including file first, then next to the playbook.
                found = next((base / name for base in (path.parent, ANSIBLE) if (base / name).is_file()), None)
                self.assertIsNotNone(found, f'{path.relative_to(ROOT)} names {name}, which does not exist')
                todo.append(found.resolve())
        self.assertGreater(len(seen), 10)
        missing = sorted(str(path.relative_to(ROOT / 'swamp')) for path in seen if str(path.relative_to(ROOT / 'swamp')) not in shipped)
        self.assertEqual(missing, [], 'add these to swamp/manifest.yaml')

    def test_required_machine_phases_use_the_existing_ansible_entry_point(self):
        expected = {'phase_13': 'tools', 'analytics': 'analytics', 'swamp_runtime_job': 'swamp',
                    'phase_52': 'php', 'phase_56': 'dns', 'analytics_cleanup': 'cleanup'}
        for job, tag in expected.items():
            step = self.jobs[job]['steps'][0]
            self.assertEqual(step['task']['behaviorType'], 'command/shell')
            command = step['task']['inputs']['run']
            self.assertIn('/opt/orbit/ansible/venv/bin/ansible-playbook', command)
            self.assertIn(f'--tags {tag} ', command)
            self.assertIn('operation-node-role-add.yml', command)
            self.assertTrue(any(tag in play['tags'] for play in self.plays))
        # The canonical projection selector must still record the Analytics Process.
        self.assertEqual(self.jobs['analytics']['steps'][0]['name'], 'Apply Analytics runtime-0')
        self.assertEqual(self.jobs['role']['steps'][0]['name'], 'Check the role')
        # Certificate signing remains at the native boundary required by the approved chart.
        self.assertEqual(self.jobs['phase_51']['steps'][0]['task']['workflowIdOrName'], 'node-role-certificate-publish')

    def test_observations_precede_pure_composition_and_machine_application(self):
        for observe, compose, apply in [('tools_read', 'tools_plan', 'phase_13'),
                                        ('publication_read', 'publication_plan', 'phase_52')]:
            self.assertEqual(self.jobs[compose]['dependsOn'][0]['job'], observe)
            self.assertEqual(self.jobs[apply]['dependsOn'][0]['job'], compose)
            steps = self.jobs[compose]['steps']
            self.assertEqual(steps[0]['task']['methodName'], 'composeRole')
            self.assertIn('node.role_add.composed', steps[1]['task']['inputs']['run'])
            self.assertEqual(steps[1]['dependsOn'][0]['step'], steps[0]['name'])

    def test_chart_exposes_each_observe_compose_variables_and_apply_step(self):
        chart = (ROOT / 'docs/cli/node/role-add.mmd').read_text()
        for job in ['tools_read', 'tools_plan', 'phase_13', 'publication_read', 'publication_plan', 'phase_52']:
            for step in self.jobs[job]['steps']:
                self.assertTrue(any('->>' in line and ': ' + step['name'] in line for line in chart.splitlines()), step['name'])

    def test_removal_waits_for_every_job_including_failed_and_skipped_container_cleanup(self):
        dependencies = {dep['job']: dep['condition'] for dep in self.jobs['cleanup']['dependsOn']}
        self.assertEqual(set(dependencies), set(self.jobs) - {'cleanup'})
        self.assertEqual(dependencies['analytics_cleanup'], {'type': 'or', 'conditions': [{'type': 'completed'}, {'type': 'skipped'}]})
        self.assertEqual([step['name'] for step in self.jobs['cleanup']['steps']], ['Remove the playbook input'])
        self.assertEqual({dep['job'] for dep in self.jobs['analytics_cleanup']['dependsOn']}, {'analytics', 'readiness', 'phase_1'})
        # A run that fails at the OS check changed nothing on the Node, so it starts no cleanup there.
        self.assertIn({'job': 'phase_1', 'condition': {'type': 'succeeded'}}, self.jobs['analytics_cleanup']['dependsOn'])
        self.assertIn('analytics == null', self.jobs['analytics_cleanup']['steps'][0]['guard'])
        self.assertIn('node.role_converge', self.jobs['analytics_cleanup']['steps'][0]['guard'])

    def test_loopback_uri_probes_disable_http_proxy(self):
        from ansible.parsing.dataloader import DataLoader
        from ansible.template import Templar, trust_as_template

        def walk(items):
            for item in items:
                if not isinstance(item, dict):
                    continue
                if 'ansible.builtin.uri' in item:
                    yield item
                for key in ('tasks', 'block', 'rescue', 'always'):
                    if isinstance(item.get(key), list):
                        yield from walk(item[key])

        loopback_only = {
            'tasks/instance-container-power.yml': {"Read Caddy's loaded configuration"},
            'tasks/node-role-runtime.yml': {'Wait for Reverb'},
        }
        for relative, names in loopback_only.items():
            tasks = {task['name']: task['ansible.builtin.uri'] for task in walk(yaml.safe_load((ANSIBLE / relative).read_text()))}
            for name in names:
                self.assertIn(name, tasks, f'{relative}: {name}')
                self.assertIs(tasks[name].get('use_proxy'), False, f'{relative}: {name}')

        per_item = [
            ('operation-node-role-add.yml', 'Check Prometheus and every exporter endpoint', lambda url: url),
            ('operation-node-role-add.yml', 'Check runtime endpoints', lambda url: {'url': url, 'require_success': True}),
            ('tasks/node-role-runtime.yml', 'Wait for Metrics', lambda url: {'url': url, 'require_success': True}),
            ('tasks/node-converge-role-check.yml', 'Check selected role endpoints', lambda url: {'url': url, 'require_success': True}),
        ]
        for relative, name, wrap in per_item:
            tasks = {task['name']: task['ansible.builtin.uri'] for task in walk(yaml.safe_load((ANSIBLE / relative).read_text()))}
            self.assertIn(name, tasks, f'{relative}: {name}')
            expr = tasks[name].get('use_proxy')
            self.assertIsInstance(expr, str, f'{relative}: {name} must decide use_proxy per item')
            for url, expected_proxy in [
                ('http://127.0.0.1:9090/-/ready', False),
                ('http://localhost:8080/', False),
                ('http://[::1]:8080/', False),
                ('http://10.45.0.2:3000/api/health', True),
                ('http://10.45.0.3:9100/metrics', True),
            ]:
                templar = Templar(loader=DataLoader(), variables={'item': wrap(url)})
                self.assertIs(templar.template(trust_as_template(expr)), expected_proxy, f'{relative}: {name} ({url})')

    def test_mixed_role_endpoint_probes_bypass_proxy_only_for_loopback(self):
        direct_hits, proxy_hits = [], []

        class DirectHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                direct_hits.append(self.path)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'ok')

            def log_message(self, *_args):
                pass

        class ProxyHandler(BaseHTTPRequestHandler):
            def do_GET(self):
                proxy_hits.append(self.path)
                status = 200 if self.path == 'http://10.45.0.2:3000/api/health' else 502
                self.send_response(status)
                self.end_headers()
                self.wfile.write(b'proxied' if status == 200 else b'refused')

            def log_message(self, *_args):
                pass

        direct = HTTPServer(('127.0.0.1', 0), DirectHandler)
        proxy = HTTPServer(('127.0.0.1', 0), ProxyHandler)
        for server in (direct, proxy):
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)

        role_check = yaml.safe_load((ANSIBLE / 'tasks/node-converge-role-check.yml').read_text())
        endpoint_task = next(
            task for item in role_check for task in item.get('block', [])
            if task.get('name') == 'Check selected role endpoints'
        )
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            play = folder / 'play.yml'
            play.write_text(json.dumps([{
                'hosts': 'localhost',
                'gather_facts': False,
                'vars': {'rt': {'probes': [
                    {'url': f'http://127.0.0.1:{direct.server_port}/ready', 'require_success': True},
                    {'url': 'http://10.45.0.2:3000/api/health', 'require_success': True},
                ]}},
                'tasks': [endpoint_task],
            }]))
            proxy_url = f'http://127.0.0.1:{proxy.server_port}'
            env = {
                **os.environ,
                'ANSIBLE_CONFIG': str(ANSIBLE / 'ansible.cfg'),
                'ANSIBLE_NOCOLOR': '1',
                'HTTP_PROXY': proxy_url,
                'http_proxy': proxy_url,
                'NO_PROXY': 'example.test',
                'no_proxy': 'example.test',
            }
            result = subprocess.run(
                [str(Path(sys.executable).with_name('ansible-playbook')), '-i', 'localhost,', '-c', 'local', str(play)],
                check=False, capture_output=True, text=True, env=env,
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(direct_hits, ['/ready'])
        self.assertEqual(proxy_hits, ['http://10.45.0.2:3000/api/health'])

    def test_composed_observations_keep_literal_jinja_and_private_modes(self):
        with tempfile.TemporaryDirectory() as folder:
            folder = Path(folder)
            (folder / 'composed.json').write_text(json.dumps({'plans': {'ci': {}, 'publications': {'n4': {'dns': {'records': '{{ not_a_variable }}'}}}}}))
            builder.build(folder, 'node.role_add.composed')
            result = (folder / 'composed.yml').read_text()
            self.assertIn('!unsafe "{{ not_a_variable }}"', result)
            self.assertEqual((folder / 'composed.yml').stat().st_mode & 0o777, 0o600)

    def test_tool_manager_keeps_mirrors_and_both_admitted_checksum_algorithms(self):
        tasks = yaml.safe_load((ANSIBLE / 'tasks/role-tool-manager.yml').read_text())
        for algorithm in ['SHA256', 'SHA512']:
            task = next(task for task in tasks if task['name'] == f'Download {algorithm} pinned Tool Manager packages')
            self.assertEqual(task['orbit_artifact']['urls'], '{{ item.urls }}')
            self.assertIn(algorithm.lower(), task['orbit_artifact'])
            self.assertIn('manager_missing_indexes', task['when'])
        names = [task['name'] for task in tasks]
        self.assertLess(names.index('Link manager resources'), names.index('Configure the pinned manager'))
        self.assertLess(names.index('Configure the pinned manager'), names.index('Publish manager launchers'))
        self.assertIn('Check pinned manager packages', names)

    def test_analytics_and_swamp_resources_keep_the_admitted_pins_and_order(self):
        analytics = yaml.safe_load((ANSIBLE / 'tasks/role-analytics.yml').read_text())
        initialize = next(task for task in analytics if task['name'] == 'Initialize the Analytics database')
        self.assertEqual(initialize['ansible.builtin.command']['argv'], '{{ item.argv }}')
        self.assertTrue(initialize['no_log'])
        runtime = next(task for task in analytics if task['name'] == 'Apply the Analytics runtime')
        self.assertEqual(runtime['community.docker.docker_container']['labels']['orbit.process.spec'], '{{ analytics.intent.installation.spec }}')
        self.assertLess(analytics.index(initialize), analytics.index(runtime))
        swamp = yaml.safe_load((ANSIBLE / 'tasks/role-swamp.yml').read_text())
        binary = next(task for task in swamp if task['name'] == 'Install pinned Swamp binary')
        self.assertEqual(binary['ansible.builtin.get_url']['checksum'], 'sha256:{{ rt.swamp.binary.sha256 }}')
        link = next(task for task in swamp if task['name'] == 'Link the pinned Swamp executable')
        self.assertEqual(link['register'], 'swamp_link')
        for name in ['Start Swamp runtime', 'Start the Swamp workers']:
            start = next(task for task in swamp if task['name'] == name)
            self.assertEqual(start['ansible.builtin.systemd']['state'], 'started')
        check = next(task for task in swamp if task['name'] == 'Check Swamp version')
        self.assertEqual(check['become_user'], '{{ rt.swamp.user }}')


class ManagerConvergenceTest(unittest.TestCase):
    def test_commands_and_runtime_copies_run_only_for_a_changed_pin_or_lock_and_retry_failure(self):
        tasks = yaml.safe_load((ANSIBLE / 'tasks/role-tool-manager.yml').read_text())
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            cache = folder / 'javascript'
            (folder / 'ansible.cfg').write_text('[defaults]\n')
            for task in tasks:
                for key in ['ansible.builtin.copy', 'ansible.builtin.file']:
                    if key in task:
                        task[key].pop('owner', None)
                        task[key].pop('group', None)
                if task['name'] == 'Check the Tool Manager':
                    task['become'] = False
                    task.pop('become_user')
                    task['ansible.builtin.command']['argv'] = [sys.executable, '--version']
            source = json.dumps(tasks).replace('/var/cache/orbit/tool-setup/', str(folder) + '/')
            (folder / 'tasks.yml').write_text(source)
            manager = {'setup': {'manager': 'javascript', 'input': {'user': 'fixture', 'pin': '1', 'lock': 'a'}},
                       'directories': [{'path': str(cache), 'owner': 'fixture', 'mode': '0755'}],
                       **{key: [] for key in ['files', 'apt_packages', 'sha256_fetches', 'sha512_fetches',
                                             'apt_artifacts', 'archives', 'links', 'launchers']},
                       'copies': [{'argv': ['sh', '-c', 'echo copy >> ' + str(folder / 'events')]}],
                       'commands': [{'argv': ['sh', '-c', 'test ! -e ' + str(folder / 'fail') + ' && echo configure >> ' + str(folder / 'events')]}]}
            def converge():
                (folder / 'play.yml').write_text(json.dumps([{'hosts': 'localhost', 'gather_facts': False,
                    'vars': {'manager': manager}, 'tasks': [{'ansible.builtin.import_tasks': str(folder / 'tasks.yml')}]}]))
                return subprocess.run([str(Path(sys.executable).with_name('ansible-playbook')), '-i', 'localhost,', '-c', 'local', str(folder / 'play.yml')],
                    check=False, capture_output=True, text=True, env={**os.environ, 'ANSIBLE_CONFIG': str(folder / 'ansible.cfg'), 'ANSIBLE_NOCOLOR': '1', 'ANSIBLE_LIBRARY': str(ANSIBLE / 'library')})
            first = converge()
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            events = (folder / 'events').read_text()
            manager['setup']['apt'] = {'proxy': 'http://changed-index-cache.invalid:3142'}
            second = converge()
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            self.assertRegex(second.stdout, r'changed=0\s')
            self.assertEqual((folder / 'events').read_text(), events)
            for key in ['pin', 'lock']:
                manager['setup']['input'][key] += '-new'
                changed = converge()
                self.assertEqual(changed.returncode, 0, changed.stdout + changed.stderr)
                events += 'copy\nconfigure\n'
                self.assertEqual((folder / 'events').read_text(), events)
            manager['setup']['input']['pin'] = 'failed-pin'
            receipt = (cache / 'configured.json').read_text()
            (folder / 'fail').touch()
            self.assertNotEqual(converge().returncode, 0)
            self.assertEqual((cache / 'configured.json').read_text(), receipt)
            (folder / 'fail').unlink()
            self.assertEqual(converge().returncode, 0)
            self.assertEqual(json.loads((cache / 'configured.json').read_text()), manager['setup']['input'])


if __name__ == '__main__':
    unittest.main()
