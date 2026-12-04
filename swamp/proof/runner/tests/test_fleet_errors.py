"""A failed `ansible-playbook` during fleet preparation names the failing task, its host and its error, through every layer that
wraps the message: Fleet.must, prepare() (which runs fleet.py in a subprocess) and the setup step's JSON line. Proof 53011 kept only the recap."""
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import fleet as fleet_module
import runner
from fakes import completed

CASES = Path(__file__).resolve().parent / 'fixtures' / 'allow.cases.yaml'
BATCHES = Path(__file__).resolve().parents[2] / 'batches.yaml'
TASK = 'TASK [orbit_proof_observer : Install the candidate observer release]'
ERROR = 'Could not find or access /var/cache/orbit-proof/observer/orbit-observer.tar.gz on the Ansible Controller.'
SECRET = 'hunter2-very-secret-value'

PLAY = f"""
PLAY [Prepare the proof observers] *********************************************

TASK [Gathering Facts] *********************************************************
ok: [nested-gateway]
ok: [nested-app-dev]
ok: [nested-app-prod]

TASK [orbit_proof_observer : Stop a failed task early] *************************
fatal: [nested-app-dev]: FAILED! => {{"changed": false, "msg": "ignored on purpose"}}
...ignoring

{TASK} *****************************
ok: [nested-gateway]
ok: [nested-app-dev]
fatal: [nested-app-prod]: FAILED! => {{"changed": false, "msg": "{ERROR}", "invocation": {{"module_args": {{"api_token": "{SECRET}", "dest": "/opt/orbit/observer"}}}}}}

TASK [orbit_proof_observer : Start the observer] *******************************
skipping: [nested-gateway]

PLAY RECAP *********************************************************************
nested-app-dev             : ok=7    changed=0    unreachable=0    failed=0    skipped=6    rescued=0    ignored=1
nested-app-prod            : ok=6    changed=0    unreachable=0    failed=1    skipped=6    rescued=0    ignored=0
nested-gateway             : ok=7    changed=0    unreachable=0    failed=0    skipped=6    rescued=0    ignored=0
""" + ''.join(f'nested-extra-{n}           : ok=7    changed=0    unreachable=0    failed=0    skipped=6\n' for n in range(10))


def assert_names_the_failure(test, message):
    test.assertIn('Install the candidate observer release', message)
    test.assertIn('nested-app-prod', message)
    test.assertIn('Could not find or access', message)
    test.assertNotIn('ignored on purpose', message)
    test.assertNotIn(SECRET, message)


class FleetErrorTest(unittest.TestCase):
    def inner_error(self):
        with patch.object(fleet_module.subprocess, 'run', return_value=completed(2, PLAY, '[WARNING]: Collection community.general does not support Ansible')):
            with self.assertRaises(fleet_module.FleetError) as raised:
                fleet_module.Fleet.must(['ansible-playbook', 'proof-observers.yml'], 'cannot prepare the candidate observers on the proof fleet', timeout=280)
        return str(raised.exception)

    def outer_error(self):
        inner = self.inner_error()
        # prepare() runs fleet.py, whose __main__ prints the inner FleetError to stderr and exits 1.
        with patch.object(fleet_module.subprocess, 'run', return_value=completed(1, '', inner + '\n')):
            with self.assertRaises(fleet_module.FleetError) as raised:
                fleet_module.prepare()
        return str(raised.exception)

    def test_must_names_the_failing_task_host_and_error_before_the_recap(self):
        message = self.inner_error()
        assert_names_the_failure(self, message)
        self.assertLess(message.index('Install the candidate observer release'), message.index('recap'))
        self.assertLessEqual(len(message), 700)

    def test_prepare_keeps_the_head_of_the_inner_message(self):
        message = self.outer_error()
        self.assertTrue(message.startswith('cannot prepare the proof fleet: exit 1, cannot prepare the candidate observers'), message)
        assert_names_the_failure(self, message)
        self.assertLessEqual(len(message), 800)

    def test_the_setup_line_keeps_the_failure(self):
        message = self.outer_error()
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as evidence, contextlib.redirect_stdout(out), \
                patch.object(runner.fleet_module, 'prepare', side_effect=fleet_module.FleetError(message)):
            code = runner.command_setup(SimpleNamespace(file=str(CASES), batches=str(BATCHES), batch='fresh-fleet', evidence=evidence))
        line = json.loads(out.getvalue().splitlines()[0])
        self.assertEqual((code, line['setup']), (1, 'failed'))
        assert_names_the_failure(self, line['failed'][0])
        self.assertLessEqual(len(line['failed'][0]), 1000)

    def test_the_case_verdict_line_keeps_the_failure(self):
        message = self.outer_error()
        line = json.loads(runner.verdict_line({'id': 'node-unreachable', 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [message]}))
        assert_names_the_failure(self, line['failed'][0])

    def test_other_output_keeps_its_bounded_tail(self):
        with patch.object(fleet_module.subprocess, 'run', return_value=completed(1, '', 'x' * 5000 + ' the end')):
            with self.assertRaises(fleet_module.FleetError) as raised:
                fleet_module.Fleet.must(['incus', 'list'], 'cannot list')
        self.assertTrue(str(raised.exception).endswith('the end'))
        self.assertLessEqual(len(str(raised.exception)), 700)

    def test_redact_masks_secrets_and_drops_environments(self):
        self.assertNotIn(SECRET, fleet_module.redact(f'"password": "{SECRET}"'))
        self.assertNotIn(SECRET, fleet_module.redact(f'Authorization: Bearer {SECRET}'))
        self.assertNotIn('MIIabc', fleet_module.redact('-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----'))
        self.assertEqual(fleet_module.redact('HOME=/root\nPATH=/bin\nAPP_KEY=base64:abc\n'), '[dropped: looks like an environment]')
        self.assertEqual(fleet_module.redact('Could not find /opt/x'), 'Could not find /opt/x')


if __name__ == '__main__':
    unittest.main()


class VerdictLineKeepsMessagesNextToCalls(unittest.TestCase):
    def test_messages_are_cut_shorter_before_they_are_dropped(self):
        verdict_line = runner.verdict_line
        calls = [{'argv': ['orbit', 'node:converge', str(n)], 'exit': 1, 'error_code': 'x.y', 'stderr': 'e' * 160} for n in range(2)]
        for count, first in ((1, 800), (2, 500)):
            line = verdict_line({'id': 'case', 'verdict': 'failed', 'failed': ['a' * first, 'short second message here', ], 'calls': calls[:count]})
            self.assertLessEqual(len(line), 1000)
            self.assertIn('short second message here', line, line)
            self.assertIn('a' * 150, line)


class RedactSeedsAndUrlCredentials(unittest.TestCase):
    def test_nats_seed_and_url_userinfo_are_masked(self):
        seed = 'SUA' + 'B' * 55
        text = fleet_module.redact(f'nats_seed={seed} url https://user:hunter2@example.test/x and bare {seed}')
        self.assertNotIn(seed, text)
        self.assertNotIn('hunter2', text)
