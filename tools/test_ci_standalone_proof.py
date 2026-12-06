"""The standalone CI proof (tools/ci-proof/ci_proof.py, ADR 0277) against a recorded Incus: the matrix it builds, the order of the
copy's lifecycle, the Club key only on standard input, cleanup on every end, capacity and the janitor, and the shadow job in ci.yml."""
import contextlib
import datetime
import importlib.util
import io
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('ci_proof', ROOT / 'tools/ci-proof/ci_proof.py')
ci_proof = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci_proof)

SHA = 'a' * 40
BUILD = 'b' * 64


class FakeIncus(ci_proof.Incus):
    """Records every argv and its stdin, and answers what the lifecycle reads."""

    def __init__(self, fail_on=None, job_exit=0, installed=BUILD):
        self.calls = []
        self.fail_on = fail_on
        self.job_exit = job_exit
        self.installed = installed
        self.copies = {}
        self.volumes = {}   # inner volume name -> created_at
        super().__init__('orbit-ci-proof', call=self.answer)

    def answer(self, argv, stdin=None, timeout=600, check=True):
        self.calls.append((argv, stdin))
        text = ' '.join(argv)
        out, code = b'', 0
        if self.fail_on and self.fail_on in text:
            code = 1
        elif 'snapshots?recursion=1' in text:
            out = json.dumps([{'name': 'base-20261206-0900-aaaa', 'created_at': '2026-12-06T09:00:00Z'},
                              {'name': 'base-20261206-1200-bbbb', 'created_at': '2026-12-06T12:00:00Z'},
                              {'name': 'manual', 'created_at': '2026-12-06T13:00:00Z'}]).encode()
        elif argv[3:7] == ['config', 'device', 'get', 'ci-proof-base'] and argv[-1] == 'source':
            out = b'inner-base\n'
        elif argv[3:7] == ['config', 'device', 'get', 'ci-proof-base'] and argv[-1] == 'pool':
            out = b'orbit-instances\n'
        elif argv[3:6] == ['storage', 'volume', 'copy']:
            self.volumes[argv[7].split('/', 1)[1]] = '2026-12-06T12:00:00Z'
        elif argv[3:6] == ['storage', 'volume', 'delete']:
            self.volumes.pop(argv[7], None)
        elif argv[3:6] == ['storage', 'volume', 'list']:
            out = json.dumps([{'name': name, 'type': 'custom', 'created_at': at} for name, at in self.volumes.items()]).encode()
        elif argv[3:5] == ['copy', 'ci-proof-base/base-20261206-1200-bbbb']:
            self.copies[argv[5]] = {'name': argv[5], 'config': {'user.ci-proof.inner': f'inner-{argv[5]}'},
                                    'expanded_devices': {'inner-pool': {'pool': 'orbit-instances'}}}
        elif argv[3:5] == ['list', '--format'] and argv[5] == 'json':
            out = json.dumps(list(self.copies.values())).encode()
        elif argv[3] == 'delete':
            self.copies.pop(argv[5], None)
        elif 'list' in argv and '-c' in argv:
            out = b'nested-gateway,RUNNING\nnested-app-dev,RUNNING\nnested-app-prod,RUNNING\n'
        elif argv[-2:] == ['rev-parse', 'HEAD']:
            out = SHA.encode() + b'\n'
        elif 'sha256sum' in argv:
            out = f'{self.installed}  /usr/local/libexec/orbit-gateway-rust\n'.encode()
        elif any(arg.endswith('runner.py') for arg in argv):
            code = self.job_exit
        if check and code:
            raise ci_proof.Refused('infrastructure', f'{text[:80]} exit {code}')
        return subprocess.CompletedProcess(argv, code, out, b'')

    def texts(self):
        return [' '.join(argv) for argv, _ in self.calls]


class StandaloneProofTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        root = Path(self.directory.name)
        self.key = root / 'club-key'
        self.key.write_text('club-secret-value\n')
        self.rust = root / 'orbit-gateway-rust'
        self.rust.write_bytes(b'binary')
        Path(str(self.rust) + '.json').write_text(json.dumps({'commit': SHA, 'sha256': BUILD}))
        self.env = {'ORBIT_CI_PROOF_CLUB_KEY_FILE': str(self.key), 'ORBIT_CI_PROOF_SLOT_DIR': str(root / 'slots'),
                    'ORBIT_CI_PROOF_MEMORY_FLOOR': '0', 'ORBIT_CI_PROOF_SLOT_WAIT': '0'}
        self.out = root / 'out'
        # The host's available memory, read from /proc/meminfo on the runner: 64 GiB here.
        original = ci_proof.available_gib
        ci_proof.available_gib = lambda: 64.0
        self.addCleanup(setattr, ci_proof, 'available_gib', original)

    def run_proof(self, incus, *extra):
        argv = ['run', '--command', 'firewall:allow', '--sha', SHA, '--ref', 'refs/pull/7/head', '--rust-bin', str(self.rust),
                '--run-id', '99', '--attempt', '1', '--out', str(self.out), *extra]
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            code = ci_proof.main(argv, env=self.env, incus=incus)
        return code, err.getvalue()

    def test_the_matrix_runs_whole_files_and_named_cases_and_skips_empty_selections(self):
        selection = {'files': [{'command': 'vault:setup', 'file': 'swamp/proof/vault/setup.cases.yaml', 'only': None},
                               {'command': 'firewall:allow', 'file': 'swamp/proof/firewall/allow.cases.yaml', 'only': ['conflict', 'protocols']},
                               {'command': 'firewall:deny', 'file': 'swamp/proof/firewall/deny.cases.yaml', 'only': []}]}
        self.assertEqual(ci_proof.matrix(selection), [{'command': 'firewall:allow', 'cases': 'conflict protocols'},
                                                      {'command': 'vault:setup', 'cases': ''}])
        for bad in ({'files': [{'command': 'firewall allow', 'only': None}]}, {'files': [{'command': 'a:b', 'only': ['x; rm']}]}):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                ci_proof.matrix(bad)

    def test_a_run_copies_the_newest_base_brings_it_to_the_head_runs_the_job_and_destroys_the_copy(self):
        incus = FakeIncus()
        code, _ = self.run_proof(incus, '--cases', 'conflict protocols')
        self.assertEqual(code, 0)
        texts = incus.texts()
        name = 'ci-proof-99-1-firewall-allow'

        def at(fragment):
            return next(index for index, text in enumerate(texts) if fragment in text)
        order = [at('storage volume copy orbit-instances/inner-base/base-20261206-1200-bbbb'), at(f'copy ci-proof-base/base-20261206-1200-bbbb {name}'),
                 at(f'start {name}'), at('git fetch'), at('checkout --quiet --force ' + SHA), at('orbit-gateway-rust-install'),
                 at('artisan migrate --force'), at('snapshot create nested-gateway base --reuse'), at(f'file push - {name}/run/orbit-club'),
                 at('runner.py job firewall:allow --case conflict --case protocols'), at(f'delete --force {name}')]
        self.assertEqual(order, sorted(order))
        self.assertIn(f'storage volume delete orbit-instances inner-{name}', texts[-1])
        self.assertEqual(incus.copies, {})

    def test_the_club_key_reaches_the_copy_only_on_standard_input(self):
        incus = FakeIncus()
        _, err = self.run_proof(incus)
        pushes = [(argv, stdin) for argv, stdin in incus.calls if stdin is not None]
        self.assertEqual(len(pushes), 1)
        self.assertEqual(pushes[0][1], b'club-secret-value')
        self.assertIn('--mode 0600 --uid 1000 --gid 1000', ' '.join(pushes[0][0]))
        self.assertFalse(any('club-secret-value' in text for text in incus.texts()))
        self.assertNotIn('club-secret-value', err)
        self.assertNotIn('club-secret-value', ' '.join(f'{key}={value}' for key, value in os.environ.items()))

    def test_a_missing_club_key_fails_fast_and_still_destroys_the_copy(self):
        self.key.write_text('')
        incus = FakeIncus()
        code, err = self.run_proof(incus)
        self.assertEqual(code, ci_proof.EXIT['club_key_missing'])
        self.assertIn('club_key_missing', err)
        self.assertFalse(any('runner.py' in text for text in incus.texts()))
        self.assertEqual(incus.copies, {})

    def test_a_failed_case_returns_the_job_exit_and_collects_the_verdict(self):
        incus = FakeIncus(job_exit=1)
        code, _ = self.run_proof(incus)
        self.assertEqual(code, 1)
        self.assertTrue(any('file pull ci-proof-99-1-firewall-allow/srv/workspace/proof-evidence/ci-verdict.json' in text for text in incus.texts()))
        self.assertEqual(incus.copies, {})

    def test_an_infrastructure_failure_after_the_copy_exists_exits_10_and_destroys_it(self):
        incus = FakeIncus(fail_on='orbit-gateway-rust-install')
        code, err = self.run_proof(incus)
        self.assertEqual(code, ci_proof.EXIT['infrastructure'])
        self.assertIn('CI proof infrastructure', err)
        self.assertEqual(incus.copies, {})

    def test_a_binary_that_is_not_the_head_build_is_refused(self):
        incus = FakeIncus(installed='c' * 64)
        code, _ = self.run_proof(incus)
        self.assertEqual(code, ci_proof.EXIT['infrastructure'])
        self.assertFalse(any('runner.py' in text for text in incus.texts()))

    def test_no_slot_within_the_wait_is_a_capacity_failure_that_makes_no_copy(self):
        self.env['ORBIT_CI_PROOF_MEMORY_FLOOR'] = '1000000'
        incus = FakeIncus()
        code, err = self.run_proof(incus)
        self.assertEqual(code, ci_proof.EXIT['capacity'])
        # Only reads and the sweep ran: no copy was made.
        self.assertFalse(any(' copy ' in f' {text} ' for text in incus.texts()))

    def test_inputs_are_validated_before_any_incus_call(self):
        incus = FakeIncus()
        for extra in (['--cases', 'ok; rm -rf /'],):
            with self.subTest(extra=extra), self.assertRaises(SystemExit):
                self.run_proof(incus, *extra)
        self.assertEqual(incus.calls, [])

    def test_the_janitor_destroys_only_old_ci_proof_copies(self):
        incus = FakeIncus()
        incus.copies = {
            'ci-proof-1-1-firewall-allow': {'name': 'ci-proof-1-1-firewall-allow', 'config': {'user.ci-proof.created': '1000', 'user.ci-proof.inner': 'inner-a'},
                                            'expanded_devices': {'inner-pool': {'pool': 'p'}}},
            'ci-proof-2-1-vault-setup': {'name': 'ci-proof-2-1-vault-setup', 'config': {'user.ci-proof.created': str(30000)}},
            'mig-firewall': {'name': 'mig-firewall', 'config': {'user.ci-proof.created': '1000'}},
        }
        args = type('Args', (), {'max_age_hours': 6})
        with contextlib.redirect_stdout(io.StringIO()):
            ci_proof.command_janitor(args, incus, 'p', now=30000)
        self.assertEqual(sorted(incus.copies), ['ci-proof-2-1-vault-setup', 'mig-firewall'])
        with self.assertRaises(ValueError):
            ci_proof.destroy_copy(incus, 'mig-firewall')

    def test_a_create_that_fails_after_the_volume_copy_leaves_no_volume(self):
        incus = FakeIncus(fail_on='copy ci-proof-base/')
        code, _ = self.run_proof(incus)
        self.assertEqual(code, ci_proof.EXIT['infrastructure'])
        self.assertEqual((incus.copies, incus.volumes), ({}, {}))
        self.assertIn('storage volume delete orbit-instances inner-ci-proof-99-1-firewall-allow', incus.texts()[-1])

    def test_the_destroy_action_removes_the_named_copy_and_its_volume(self):
        incus = FakeIncus()
        name = 'ci-proof-99-1-firewall-allow'
        incus.copies[name] = {'name': name, 'config': {}, 'expanded_devices': {'inner-pool': {'pool': 'orbit-instances'}}}
        incus.volumes['inner-' + name] = '2026-12-06T12:00:00Z'
        code = ci_proof.main(['destroy', '--command', 'firewall:allow', '--run-id', '99', '--attempt', '1'], env=self.env, incus=incus)
        self.assertEqual((code, incus.copies, incus.volumes), (0, {}, {}))

    def test_a_run_first_sweeps_what_killed_jobs_left_but_not_a_create_in_flight(self):
        incus = FakeIncus()
        old = ci_proof.time.time() - 4 * 3600
        incus.copies['ci-proof-1-1-vault-setup'] = {'name': 'ci-proof-1-1-vault-setup', 'config': {'user.ci-proof.created': str(int(old))},
                                                     'expanded_devices': {'inner-pool': {'pool': 'orbit-instances'}}}
        incus.volumes['inner-ci-proof-1-1-vault-setup'] = '2026-12-01T00:00:00Z'
        incus.volumes['inner-ci-proof-2-1-orphan'] = '2026-12-01T00:00:00Z'
        young = datetime.datetime.now(datetime.timezone.utc).isoformat()
        incus.volumes['inner-ci-proof-3-1-in-flight'] = young
        incus.volumes['inner-other'] = '2026-12-01T00:00:00Z'
        code, _ = self.run_proof(incus)
        self.assertEqual(code, 0)
        self.assertEqual(incus.copies, {})
        self.assertEqual(sorted(incus.volumes), ['inner-ci-proof-3-1-in-flight', 'inner-other'])

    def test_the_sweep_ages_an_unlabelled_copy_by_its_incus_creation_time(self):
        # A run cancelled during `incus copy` leaves a copy without the user.ci-proof.created label.
        incus = FakeIncus()
        now = datetime.datetime(2026, 12, 6, 12, 0, tzinfo=datetime.timezone.utc).timestamp()
        incus.copies = {
            'ci-proof-1-1-old': {'name': 'ci-proof-1-1-old', 'created_at': '2026-12-06T05:00:00Z', 'config': {}},
            'ci-proof-2-1-young': {'name': 'ci-proof-2-1-young', 'created_at': '2026-12-06T11:30:00Z', 'config': {}},
            'ci-proof-3-1-unknown': {'name': 'ci-proof-3-1-unknown', 'config': {}},
        }
        removed = ci_proof.sweep(incus, None, 3, now)
        self.assertEqual(removed, ['ci-proof-1-1-old'])
        self.assertEqual(sorted(incus.copies), ['ci-proof-2-1-young', 'ci-proof-3-1-unknown'])

    def test_copy_names_are_unique_per_run_and_fit_incus(self):
        name = ci_proof.copy_name('123456789012', '3', 'websocket:app:rotate:' + 'x' * 80)
        self.assertTrue(name.startswith('ci-proof-123456789012-3-websocket-app-rotate'))
        self.assertLessEqual(len(name), 63)


class ShadowJobTest(unittest.TestCase):
    """The shadow job in ci.yml: inert until its runner exists, never part of Required checks, least privilege."""

    def setUp(self):
        self.workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        self.jobs = self.workflow['jobs']

    def test_without_the_runner_variable_a_hosted_job_says_why_it_skipped(self):
        inert = self.jobs['standalone-proof-inert']
        self.assertIn("vars.ORBIT_CI_PROOF_RUNNER == ''", inert['if'])
        self.assertEqual(inert['runs-on'], 'ubuntu-26.04')
        self.assertIn('No standalone proof runner yet', inert['steps'][0]['run'])

    def test_the_proof_matrix_runs_only_on_the_configured_runner_and_only_for_same_repository_pull_requests(self):
        proof = self.jobs['standalone-proof']
        for condition in ("vars.ORBIT_CI_PROOF_RUNNER != ''", "github.event_name == 'pull_request'",
                          'github.event.pull_request.head.repo.full_name == github.repository'):
            self.assertIn(condition, proof['if'])
        self.assertTrue(proof['runs-on'].startswith('${{ fromJSON(vars.ORBIT_CI_PROOF_RUNNER || '))
        self.assertTrue(proof['continue-on-error'])
        self.assertFalse(proof['strategy']['fail-fast'])
        self.assertEqual(proof['permissions'], {'contents': 'read', 'actions': 'read'})
        self.assertTrue(proof['concurrency']['cancel-in-progress'])

    def test_the_shadow_jobs_are_not_required(self):
        required = self.jobs['required']['needs']
        for job in ('standalone-proof', 'standalone-proof-inert', 'standalone-proof-binary', 'standalone-proof-plan'):
            self.assertNotIn(job, required)

    def test_a_cancel_still_destroys_the_copy_and_the_binary_must_be_the_head_build(self):
        proof = self.jobs['standalone-proof']
        cleanup, = [step for step in proof['steps'] if step.get('name') == 'Destroy the copy']
        self.assertEqual(cleanup['if'], 'always()')
        self.assertIn('ci_proof.py destroy', cleanup['run'])
        prove, = [step for step in proof['steps'] if 'ci_proof.py run' in step.get('run', '')]
        self.assertIn('rust-gateway-version.json', prove['run'])
        self.assertIn('"$built" != "$SHA"', prove['run'])
        names = [step.get('with', {}).get('name') for job in self.jobs.values() for step in job.get('steps', [])
                 if 'upload-artifact' in str(step.get('uses'))]
        self.assertEqual(names.count('standalone-proof-rust-gateway'), 1)

    def test_the_job_passes_no_secret(self):
        text = (ROOT / '.github/workflows/ci.yml').read_text()
        block = text.split('\n  standalone-proof-plan:\n', 1)[1].split('\n  required:\n', 1)[0]
        self.assertNotIn('secrets.', block)


if __name__ == '__main__':
    unittest.main()
