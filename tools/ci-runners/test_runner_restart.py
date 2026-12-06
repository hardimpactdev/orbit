"""Check the restart policy that `register` gives each runner's systemd unit, without a container or systemd."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SETUP = Path(__file__).with_name('setup.sh').read_text()


def restart_script() -> str:
    """The text of RUNNER_RESTART as setup.sh assigns it."""
    return SETUP.split("\nRUNNER_RESTART='", 1)[1].split("\n'\n", 1)[0]


class RunnerRestartTest(unittest.TestCase):
    def test_register_applies_the_restart_policy_before_it_starts_the_runner(self):
        register = SETUP.split('\nregister() {', 1)[1].split('\n}\n', 1)[0]
        self.assertLess(register.index('./svc.sh install runner'), register.index('"$RUNNER_RESTART"'))
        self.assertLess(register.index('"$RUNNER_RESTART"'), register.index('./svc.sh start'))

    def test_a_runner_unit_restarts_after_an_oom_kill_and_systemd_reloads_only_on_a_change(self):
        # sabre, 2026-12-04: the OOM killer ended all five runners (Result=oom-kill), and svc.sh's unit has no Restart=, so they
        # stayed failed. Restart=on-failure covers an OOM kill; a stop through systemctl is no failure.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            runner, units, calls = root / 'runner', root / 'units', root / 'calls'
            runner.mkdir()
            (runner / '.service').write_text('actions.runner.hardimpactdev.ci-sabre-1.service\n')
            shim = root / 'systemctl'
            shim.write_text('#!/bin/sh\necho "systemctl $*" >> "$RESTART_CALLS"\n')
            shim.chmod(0o755)
            program = (restart_script().replace('/home/runner/actions-runner', str(runner))
                       .replace('/etc/systemd/system', str(units)))
            env = {**os.environ, 'PATH': f'{root}:{os.environ["PATH"]}', 'RESTART_CALLS': str(calls)}
            for _ in range(2):
                subprocess.run(['bash', '-euo', 'pipefail', '-c', program], env=env, check=True, capture_output=True, text=True)
            dropin = units / 'actions.runner.hardimpactdev.ci-sabre-1.service.d' / '50-orbit-restart.conf'
            self.assertEqual(dropin.read_text(), '# Managed by Orbit (tools/ci-runners/setup.sh).\n[Service]\n'
                                                 'Restart=on-failure\nRestartSec=15\n')
            self.assertEqual(calls.read_text().splitlines(), ['systemctl daemon-reload'])


if __name__ == '__main__':
    unittest.main()
