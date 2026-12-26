"""The device discovery case reaches its door checks: its setup obeys the Hub's create rules and its guest script runs."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PROOF_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(PROOF_ROOT / 'runner'))
sys.path.insert(0, str(Path(__file__).resolve().parent))

import runner
import spec as spec_module
from test_runner import FakeFleet

INSTANCE = 7
KEY = f'instance-{INSTANCE}.synthetic'
SYSTEMCTL = '#!/bin/sh\necho "$PROOF_PID"\n'
# The door's order: the credential's Instance must be the sender before the Hub checks the credential.
CURL = f'''#!{sys.executable}
import sys
args = sys.argv[1:]
bearer = sys.stdin.read().split()[-1]
url = next(a for a in args if a.startswith('http'))
if url.endswith('/api/v1/nodes'):
    code = 404
elif bearer.split('.')[0] != 'instance-{INSTANCE}':
    code = 403
elif bearer != '{KEY}':
    code = 401
else:
    code = 200 if url.endswith('/devices/nodes') else 403
print(args[args.index('-w') + 1].replace('%{{http_code}}', str(code)).replace('\\\\n', ''))
'''


class Fleet(FakeFleet):
    """A Hub without the Project's default Instance, and an app-dev guest that runs the case's own script."""

    def __init__(self, tools, pid):
        super().__init__()
        self.tools, self.pid, self.created = tools, pid, []

    def api(self, request, timeout=60):
        self.api_calls.append(request)
        method, path = request['method'], request['path'].removeprefix('/api/v1/')
        reply = {'status': 200, 'body': {'data': []}}
        if (method, path) == ('POST', 'projects'):
            reply = {'status': 201, 'body': {'data': {'slug': request['body']['slug'], 'id': 1}}}
        elif (method, path) == ('POST', 'instances'):
            name = request['body']['name']
            if name != 'default' and 'default' not in self.created:
                return {'status': 409, 'body': {'error': {'code': 'instance.default_missing'}}}
            self.created.append(name)
            reply = {'status': 202, 'body': {'data': {'id': 'op'}}, 'operation': {'status': 'succeeded'}}
        elif (method, path) == ('GET', 'instances'):
            reply['body']['data'] = [
                {'id': INSTANCE, 'name': name, 'node': 'app-dev', 'container': f'instance-{INSTANCE}', 'power': 'awake',
                 'project': 'proof-devices', 'kind': 'development', 'default': name == 'default'}
                for name in self.created]
        elif path == 'devices/nodes':
            reply = {'status': 403, 'body': {'error': {'code': 'devices.agent_refused'}}}
        elif method == 'DELETE' and path.startswith('instances/'):
            reply = {'status': 202, 'body': {}, 'operation': {'status': 'succeeded'}}
        return {'headers': {}, 'request_id': None, 'text': None, 'secs': 0.01, 'operation': None,
                'operation_error': None, **reply}

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        self.sh_calls.append((node, command, stdin_text))
        env = {'PATH': f"{self.tools}:{os.environ['PATH']}", 'PROOF_PID': str(self.pid)}
        return subprocess.run(['sh', '-s'], input=stdin_text, env=env, capture_output=True, text=True, timeout=30)


@unittest.skipUnless(sys.platform == 'linux', 'the guest script reads /proc')
class DeviceDiscoveryCaseTest(unittest.TestCase):
    def test_the_case_passes_through_every_door_check(self):
        suite = spec_module.load(PROOF_ROOT / 'devices' / 'node-list.cases.yaml', runner.BATCHES)
        case = suite.case('agent-device-discovery-through-the-door')
        with tempfile.TemporaryDirectory() as tmp:
            tools = Path(tmp) / 'tools'
            tools.mkdir()
            for name, text in (('systemctl', SYSTEMCTL), ('curl', CURL)):
                (tools / name).write_text(text)
                (tools / name).chmod(0o755)
            server = subprocess.Popen(['sleep', '60'], env={
                'PATH': os.environ['PATH'], 'ORBIT_SERVICES_URL': 'http://10.253.7.1:8319', 'ORBIT_MODEL_KEY': KEY})
            try:
                fleet = Fleet(tools, server.pid)
                result, _ = runner.execute(case, fleet, suite, Path(tmp))
            finally:
                server.kill()
                server.wait()
        self.assertEqual(result['verdict'], 'passed', result)
        node, command, _ = fleet.sh_calls[0]
        self.assertEqual(node, 'app-dev')
        self.assertIn(f'instance-{INSTANCE}', command)


if __name__ == '__main__':
    unittest.main()
