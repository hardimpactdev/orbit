"""A fake copy for the fleet-reset tests: every Incus call is recorded, none runs.

The copy holds three nested containers. `run` answers `incus list`, `stop`, `snapshot restore`, `start`, `exec` and the pid-file clear,
the Club key commands as root, and the nested Gateway's health reads over curl. swamp/tests/instance_fleet_reset_test.py tests the
shared callable with it, swamp/proof/runner/tests/test_fleet_reset.py the proof job's whole reset.
"""
import json
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'ansible'))
import instance_fleet_reset as reset_module  # noqa: E402

GUESTS = list(reset_module.GUESTS)
KEY = 'club-secret-value-0123456789'


def done(argv, code=0, out='', err=''):
    return subprocess.CompletedProcess(argv, code, out, err)


class FakeCopy:
    """A copy whose inner Incus runs the three nested containers. `fail` maps a step name to the stderr it fails with."""

    def __init__(self, running=GUESTS, snapshots=('base',)):
        self.state = {name: 'RUNNING' if name in running else 'STOPPED' for name in GUESTS}
        self.snapshots = set(snapshots)
        self.calls, self.stdin = [], []
        self.fail = {}
        self.key_present = True
        self.migrate_out = '   INFO  Nothing to migrate.\n'
        self.doctor = '{"data":{"healthy":true,"nodes":[]}}'
        self.nodes = [{'name': role, 'agent': {'state': 'online'}} for role in ('gateway', 'app-dev', 'app-prod')] + [
            {'name': 'operator', 'wireguard_public_key': 'k' * 43 + '='}]
        self.clock = 0.0
        self.prefix = []   # the outer prefix the program gets, stripped before the fake reads a command
        self.projects = []   # the `--project` of each inner Incus call that names one

    def run(self, argv, capture_output=True, text=True, timeout=None, input=None, stdin=None):
        self.calls.append(list(argv))
        if input is not None:
            self.stdin.append(input)
        words = list(argv)
        while words and words[0] in ('timeout', 'sudo', '-n') or (words and words[0].isdigit()):
            words = words[1:]
        if self.prefix and words[:len(self.prefix)] == self.prefix:
            words = words[len(self.prefix):]
            while words and words[0] in ('timeout',) or (words and words[0].isdigit()):
                words = words[1:]
        if words[:1] == ['curl']:
            if any(word.endswith('/api/v1/doctor') for word in words):
                return done(argv, 0, self.doctor)
            return done(argv, 0, json.dumps({'data': self.nodes}))
        if words[:1] == ['test']:
            return done(argv, 0 if self.key_present else 1)
        if words[:2] == ['sh', '-c']:
            if 'club' in self.fail:
                return done(argv, 1, '', self.fail['club'])
            self.key_present = True
            return done(argv)
        if words[:1] == ['python3']:
            if 'pids' in self.fail:
                return done(argv, 1, '', self.fail['pids'])
            names = words[words.index(reset_module.POOLS) + 1:]
            skipped = [name for name in names if self.state[name] != 'STOPPED']
            return done(argv, 0, json.dumps({'removed': [f'{name}/orbitinst0' for name in names if name not in skipped],
                                              'skipped': skipped, 'unsafe': []}))
        assert words[0] == 'incus', argv
        if words[1:2] == ['--project']:
            self.projects.append(words[2])
            words = [words[0], *words[3:]]
        verb = words[1]
        if verb == 'list':
            return done(argv, 0, ''.join(f'{name},{state}\n' for name, state in self.state.items()))
        if verb == 'stop':
            for name in words[3:]:
                self.state[name] = 'STOPPED'
            return done(argv)
        if verb == 'snapshot':
            name, snapshot = words[3], words[4]
            if f'restore:{name}' in self.fail or snapshot not in self.snapshots:
                return done(argv, 1, '', self.fail.get(f'restore:{name}', f'Snapshot "{snapshot}" not found'))
            return done(argv)
        if verb == 'start':
            if 'start' in self.fail and len(words) > 3:
                return done(argv, 1, '', self.fail['start'])
            for name in words[2:]:
                self.state[name] = 'RUNNING'
            return done(argv)
        if verb == 'exec':
            rest = words[words.index('--') + 1:]
            if rest[:2] == ['systemctl', 'is-active']:
                return done(argv, 0, 'active\n' * (len(rest) - 2))
            if 'artisan' in rest:
                if 'migrate' in self.fail:
                    return done(argv, 1, '', self.fail['migrate'])
                return done(argv, 0, self.migrate_out)
            if rest[:2] == ['systemctl', 'restart']:
                return done(argv)
        raise AssertionError(f'the fake copy does not know {argv}')

    def host(self, **kwargs):
        return reset_module.Host.local(run=self.run, **kwargs)

    def now(self):
        return self.clock

    def tick(self, seconds):
        self.clock += seconds

    def incus(self, verb):
        def inner(call):
            return len(call) - 1 - call[::-1].index('incus')
        return [call for call in self.calls if 'incus' in call and call[inner(call) + 1] == verb]
