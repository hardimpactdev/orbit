"""The proof CI step fails unless `orbit proof:run` exits cleanly and every case passed."""
import importlib.machinery
import importlib.util
import io
import json
import os
import select
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import yaml

SCRIPT = Path(__file__).resolve().parents[1] / 'bin/ci-proof-run'
loader = importlib.machinery.SourceFileLoader('ci_proof_run', str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
proof = importlib.util.module_from_spec(spec)
loader.exec_module(proof)

SHA = 'a' * 40


def child_of(output, returncode=0, wait=None):
    """A started `orbit proof:run` that prints `output` and exits with `returncode`; `wait` replaces its wait."""
    child = Mock(returncode=returncode, stdout=io.StringIO(output), stderr=io.StringIO(''))
    child.wait.side_effect = wait or (lambda timeout=None: returncode)
    return child


def document(*verdicts, wrapper=None):
    result = {'outcome': 'passed', 'cases': [{'command': 'firewall:allow', 'file': 'swamp/proof/firewall/allow.cases.yaml', 'case': f'case-{i}',
                                              'verdict': verdict} for i, verdict in enumerate(verdicts)]}
    return json.dumps({wrapper: {'result': result}} if wrapper else {'result': result})


class EvaluateTest(unittest.TestCase):
    def test_all_cases_passed(self):
        for wrapper in (None, 'data', 'operation'):
            with self.subTest(wrapper=wrapper):
                passed, lines = proof.evaluate(0, document('passed', 'passed', wrapper=wrapper))
                self.assertTrue(passed)
                self.assertIn('| firewall:allow | case-0 |  | passed |', lines)

    def test_the_ci_summary_names_the_case_and_selection_reason(self):
        output = json.dumps({'result': {'outcome': 'passed', 'selected_commands': ['demo:run'],
                                       'cases': [{'command': 'demo:run', 'case': 'changed-case', 'reason': 'uses changed fixture', 'verdict': 'passed'}]}})
        passed, lines = proof.evaluate(0, output)
        self.assertTrue(passed)
        self.assertIn('| demo:run | changed-case | uses changed fixture | passed |', lines)

    def test_any_other_verdict_fails(self):
        for verdict in ('failed', 'unrun', 'skipped', ''):
            with self.subTest(verdict=verdict):
                self.assertFalse(proof.evaluate(0, document('passed', verdict))[0])

    def test_a_nonzero_exit_fails_even_when_the_cases_passed(self):
        self.assertFalse(proof.evaluate(1, document('passed'))[0])

    def test_a_missing_or_unreadable_result_fails(self):
        for output in ('', 'not json', '{}', '{"error": {"code": "proof.path_unmapped"}}', '[]'):
            with self.subTest(output=output):
                self.assertFalse(proof.evaluate(0, output)[0])

    def test_malformed_case_rows_cannot_be_discarded_to_turn_a_report_green(self):
        for cases in (None, {}, 'bad', [{'command': 'firewall:allow', 'verdict': 'passed'}, None]):
            output = json.dumps({'result': {'outcome': 'passed', 'cases': cases}})
            self.assertFalse(proof.evaluate(0, output)[0])

    def test_a_passed_proof_without_a_case_that_ran_fails(self):
        self.assertFalse(proof.evaluate(0, json.dumps({'result': {'outcome': 'passed', 'cases': []}}))[0])

    def test_any_outcome_other_than_passed_or_nothing_to_prove_fails(self):
        for outcome in ('failed', 'interrupted', 'unrun', '', None):
            with self.subTest(outcome=outcome):
                output = json.dumps({'result': {'outcome': outcome, 'cases': [{'command': 'firewall:allow', 'case': 'a', 'verdict': 'passed'}]}})
                self.assertFalse(proof.evaluate(0, output)[0])

    def test_nothing_to_prove_with_a_case_row_fails(self):
        output = json.dumps({'result': {'outcome': 'nothing_to_prove', 'cases': [{'command': 'firewall:allow', 'case': 'a', 'verdict': 'passed'}]}})
        self.assertFalse(proof.evaluate(0, output)[0])

    def test_a_row_of_the_gateway_names_its_program(self):
        output = json.dumps({'result': {'outcome': 'passed', 'cases': [{'command': 'firewall:allow', 'program': 'swamp/proof/firewall/allow.cases.yaml', 'verdict': 'passed'}]}})
        passed, lines = proof.evaluate(0, output)
        self.assertTrue(passed)
        self.assertIn('| firewall:allow | allow.cases.yaml |  | passed |', lines)

    def test_nothing_to_prove_passes_and_lists_uncovered_paths(self):
        output = json.dumps({'result': {'outcome': 'nothing_to_prove', 'cases': [],
                                        'uncovered': [{'path': 'swamp/x.yaml', 'reason': 'none: no case yet'}]}})
        passed, lines = proof.evaluate(0, output)
        self.assertTrue(passed)
        self.assertIn('Uncovered: swamp/x.yaml (none: no case yet)', lines)


    def test_a_proof_refused_at_admission_fails_and_says_why(self):
        output = json.dumps({'status': 'failed', 'error_code': 'proof.queue_unavailable', 'result': {'outcome': 'failed', 'cases': [], 'uncovered': []},
                             'error': {'code': 'proof.queue_unavailable', 'detail': 'The Gateway could not queue the admission of the proof.'}})
        passed, lines = proof.evaluate(1, output)
        self.assertFalse(passed)
        self.assertIn('No case ran.', lines)
        self.assertIn('Error: proof.queue_unavailable The Gateway could not queue the admission of the proof.', lines)


    def test_a_failed_proof_without_a_result_still_says_why(self):
        output = json.dumps({'status': 'failed', 'error': {'code': 'proof.queue_unavailable', 'detail': 'The Gateway could not queue the admission of the proof.'}})
        passed, lines = proof.evaluate(1, output)
        self.assertFalse(passed)
        self.assertIn('Error: proof.queue_unavailable The Gateway could not queue the admission of the proof.', lines)


class TrustLossReportTest(unittest.TestCase):
    def test_only_explicit_failed_no_case_trust_refusal_can_skip(self):
        payload = {'status': 'failed', 'error': {'code': 'proof.commit_untrusted'},
                   'result': {'outcome': 'failed', 'cases': []}}
        for wrapper in (None, 'data', 'operation'):
            output = json.dumps({wrapper: payload} if wrapper else payload)
            self.assertEqual(proof.report(1, output, SHA, 'key', allow_trust_skip=True)[0], 'skipped')
            self.assertEqual(proof.report(1, output, SHA, 'key')[0], 'failed')
        for outcome, cases, code in (('failed', [{'verdict': 'failed'}], 1),
                                     ('failed', [{'verdict': 'passed'}], 1),
                                     ('interrupted', [], 1), ('failed', None, 1),
                                     ('failed', [], 130), ('failed', [], 143), ('failed', [], 124), ('failed', [], -2)):
            with self.subTest(outcome=outcome, cases=cases, code=code):
                payload['result'] = {'outcome': outcome, 'cases': cases}
                self.assertNotEqual(proof.report(code, json.dumps(payload), SHA, 'key', allow_trust_skip=True)[0], 'skipped')
        self.assertEqual(proof.report(1, '{"error":{"code":"proof.commit_untrusted"}}', SHA, 'key', allow_trust_skip=True)[0], 'failed')
    def test_interrupted_operation_status_and_timeout_never_skip_even_with_trust_error(self):
        from unittest.mock import Mock, patch
        payload = {'status': 'interrupted', 'error': {'code': 'proof.commit_untrusted'},
                   'result': {'outcome': 'failed', 'cases': []}}
        self.assertEqual(proof.report(1, json.dumps(payload), SHA, 'key', allow_trust_skip=True)[0], 'failed')
        payload['status'] = 'failed'
        child = child_of(json.dumps(payload), wait=[subprocess.TimeoutExpired('orbit', 1), 1])
        with patch.object(subprocess, 'Popen', return_value=child), patch.object(proof.signal, 'signal'):
            code, output = proof.run(SHA, 'key', 'orbit')
        self.assertEqual(code, 124)
        child.send_signal.assert_called_once_with(proof.signal.SIGINT)
        self.assertEqual(proof.report(code, output, SHA, 'key', allow_trust_skip=True)[0], 'failed')


class CallTest(unittest.TestCase):
    def test_proof_runs_the_cases_orbit_selects_for_one_commit(self):
        # No range and no run-everything path: those served only the removed after-merge proof.
        child = child_of('{}')
        with patch.object(proof.subprocess, 'Popen', return_value=child) as start, patch.object(proof.signal, 'signal'):
            proof.run(SHA, 'key', 'orbit')
        self.assertEqual(['orbit', 'proof:run', SHA, '--json', '--idempotency-key', 'key'], start.call_args.args[0])



class CapacityReportTest(unittest.TestCase):
    def capacity(self):
        return {'id': 73, 'status': 'failed', 'error': {'code': 'tasks.capacity_unavailable', 'detail': 'private host detail'},
                'result': {'commit': SHA, 'outcome': 'failed', 'cases': [], 'selected_commands': ['firewall:allow']}}

    def test_capacity_failure_stays_failed_in_every_envelope(self):
        for wrapper in (None, 'data', 'operation'):
            payload = self.capacity()
            output = json.dumps({wrapper: payload} if wrapper else payload)
            outcome, lines, receipt = proof.report(1, output, SHA, 'ci-proof.7.2')
            self.assertEqual('failed', outcome)
            self.assertIn('No case ran.', lines)
            self.assertEqual('failed', receipt['outcome'])
            self.assertEqual(['firewall:allow'], receipt['selected_commands'])


class InterruptedReportTest(unittest.TestCase):
    def test_interruption_stays_inconclusive_in_every_envelope_even_with_passed_rows(self):
        for wrapper in (None, 'data', 'operation'):
            for cases in ([], [{'command': 'firewall:allow', 'case': 'done', 'verdict': 'passed'},
                               {'command': 'firewall:allow', 'case': 'later', 'verdict': 'unrun'}],
                          [{'command': 'firewall:allow', 'case': 'done', 'verdict': 'passed'}],
                          [{'command': 'firewall:allow', 'verdict': 'passed'}, None]):
                for code in (0, 1, 3):
                    with self.subTest(wrapper=wrapper, cases=cases, code=code):
                        payload = {'id': 73, 'status': 'interrupted', 'error': {'code': 'proof.run_interrupted'},
                                   'result': {'outcome': 'interrupted', 'cases': cases, 'selected_commands': ['firewall:allow']}}
                        output = json.dumps({wrapper: payload} if wrapper else payload)
                        outcome, lines, receipt = proof.report(code, output, SHA, 'ci-proof.7.2')
                        self.assertFalse(proof.evaluate(code, output)[0])
                        self.assertEqual('interrupted', outcome)
                        self.assertEqual({'commit': SHA, 'idempotency_key': 'ci-proof.7.2', 'operation_id': 73,
                                          'outcome': 'interrupted', 'selected_commands': ['firewall:allow'],
                                          'error_code': 'proof.run_interrupted', 'operation_status': 'interrupted', 'started_at': None,
                                          'caller': {'exit_status': code, 'http_status': None, 'error_detail': None, 'transport_error': None}}, receipt)

    def test_a_completed_failure_stays_visible_alongside_interrupted_coverage(self):
        output = json.dumps({'result': {'outcome': 'failed', 'selected_commands': ['firewall:allow', 'firewall:deny'],
                                       'cases': [{'command': 'firewall:allow', 'case': 'done', 'verdict': 'failed'},
                                                 {'command': 'firewall:deny', 'case': 'later', 'verdict': 'unrun'}]}})
        outcome, lines, receipt = proof.report(1, output, SHA, 'ci-proof.7.2')
        self.assertEqual('failed', outcome)
        self.assertEqual('failed', receipt['outcome'])
        self.assertIn('| firewall:allow | done |  | failed |', lines)
        self.assertIn('| firewall:deny | later |  | unrun |', lines)



class RunTest(unittest.TestCase):
    def test_full_admission_and_execution_budgets_fit_before_cancellation(self):
        output = document('passed')

        def wait(timeout=None):
            if timeout is not None and timeout < (120 + 120) * 60:
                raise subprocess.TimeoutExpired('orbit', timeout)
            return 0

        child = child_of(output, wait=wait)
        with patch.object(proof.subprocess, 'Popen', return_value=child), patch.object(proof.signal, 'signal'):
            self.assertEqual(proof.run(SHA, 'key', 'orbit'), (0, output))
        child.send_signal.assert_not_called()
        child.wait.assert_called_once_with(timeout=270 * 60)
        for file in ('ci.yml', 'proof-outside.yml'):
            workflow = yaml.safe_load((SCRIPT.parent.parent / '.github/workflows' / file).read_text())
            self.assertEqual(workflow['jobs']['proof-run']['timeout-minutes'], proof.WAIT // 60 + 5)

    def run_script(self, orbit_body, env=None):
        with tempfile.TemporaryDirectory() as tmp:
            orbit = Path(tmp, 'orbit')
            orbit.write_text('#!/bin/sh\n' + orbit_body)
            orbit.chmod(orbit.stat().st_mode | stat.S_IXUSR)
            summary = Path(tmp, 'summary.md')
            environment = {'PATH': tmp + os.pathsep + '/usr/bin:/bin', 'PROOF_SHA': SHA, 'GITHUB_RUN_ID': '7',
                           'GITHUB_RUN_ATTEMPT': '2', 'GITHUB_STEP_SUMMARY': str(summary),
                           'GITHUB_OUTPUT': str(Path(tmp, 'outputs')), 'PROOF_RECEIPT': str(Path(tmp, 'receipt.json')), **(env or {})}
            done = subprocess.run([str(SCRIPT)], env=environment, capture_output=True, text=True, timeout=60)
            self.outputs = Path(tmp, 'outputs').read_text() if Path(tmp, 'outputs').exists() else ''
            self.receipt = json.loads(Path(tmp, 'receipt.json').read_text()) if Path(tmp, 'receipt.json').exists() else None
            return done, summary.read_text() if summary.exists() else ''

    def test_the_followed_operation_reaches_the_job_log_while_the_proof_runs(self):
        # CI run 47270753367 printed "Following operation 51637" only when the proof ended, 2 h 05 min after the CLI said it.
        with tempfile.TemporaryDirectory() as tmp:
            orbit, release = Path(tmp, 'orbit'), Path(tmp, 'release')
            orbit.write_text(f'#!/bin/sh\necho "Following operation 51637. Read it with: orbit operation:show 51637" >&2\n'
                             f'while [ ! -e {release} ]; do sleep 0.1; done\n' + "cat <<'JSON'\n" + document('passed') + '\nJSON\n')
            orbit.chmod(orbit.stat().st_mode | stat.S_IXUSR)
            environment = {'PATH': tmp + os.pathsep + '/usr/bin:/bin', 'PROOF_SHA': SHA, 'GITHUB_RUN_ID': '7', 'GITHUB_RUN_ATTEMPT': '2'}
            script = subprocess.Popen([str(SCRIPT)], env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            try:
                ready, _, _ = select.select([script.stderr], [], [], 20)
                line = script.stderr.readline() if ready else ''
            finally:
                release.touch()
                script.communicate(timeout=60)
            self.assertIn('Following operation 51637', line)
            self.assertEqual(0, script.returncode)

    def test_the_receipt_keeps_the_exact_last_4_kib_of_stderr_when_the_boundary_falls_inside_a_line(self):
        # 1 MiB on stdout, then a long stderr line and a short one: the receipt keeps the end of the long line, not only the short one.
        long_line = ''.join(chr(ord('a') + index % 26) for index in range(6000))
        done, _ = self.run_script(f"head -c 1048576 /dev/zero | tr '\\0' x\nprintf '%s\\n' '{long_line}' >&2\nprintf 'last error\\n' >&2\nexit 17\n")
        self.assertEqual(17, done.returncode)
        expected = (long_line + '\nlast error\n')[-4096:]
        self.assertEqual(expected, self.receipt['caller']['cli_stderr'])
        self.assertEqual(4096, len(self.receipt['caller']['cli_stderr'].encode()))
        self.assertEqual(17, self.receipt['caller']['exit_status'])
        self.assertIn(long_line + '\nlast error\n', done.stderr)

    def test_passes_only_the_sha_and_the_run_key_and_writes_the_summary(self):
        done, summary = self.run_script('printf "%s\\n" "$*" >&2\ncat <<\'JSON\'\n' + document('passed') + '\nJSON\n')
        self.assertEqual(0, done.returncode, done.stderr)
        self.assertIn(f'proof:run {SHA} --json --idempotency-key ci-proof.7.2', done.stderr)
        self.assertIn('passed', summary)
        caveat = 'Proof base refresh does not yet reconverge nested Node OS state; the snapshot can retain enrollment-era policy.'
        self.assertIn(caveat, summary)
        self.assertIn(caveat, done.stdout)

    def test_carried_changes_use_the_exact_base_and_require_actual_passed_cases(self):
        base = 'b' * 40
        passed = json.loads(document('passed'))
        passed['result']['commit'] = SHA
        nothing = {'result': {'outcome': 'nothing_to_prove', 'commit': SHA, 'cases': []}}
        wrong = json.loads(document('passed'))
        wrong['result']['commit'] = base
        for result, expected in ((passed, 0), (nothing, 1), (wrong, 1)):
            with self.subTest(result=result):
                script = f'''printf '%s\\n' "$*" >&2
cat <<'JSON'
{json.dumps(result)}
JSON
'''
                done, _ = self.run_script(script, {'PROOF_BASE': base})
                self.assertEqual(done.returncode, expected, done.stderr)
                self.assertIn(f'proof:run {SHA} --json --idempotency-key ci-proof.7.2 --base {base}', done.stderr)
                self.assertEqual(self.receipt['base'], base)

    def test_pr_range_accepts_nothing_to_prove_only_for_its_head(self):
        base = 'b' * 40
        for commit, expected in ((SHA, 0), (base, 1)):
            with self.subTest(commit=commit):
                result = {'outcome': 'nothing_to_prove', 'commit': commit, 'cases': [], 'selected_commands': []}
                done, _ = self.run_script("cat <<'JSON'\n" + json.dumps({'result': result}) + "\nJSON\n",
                                          {'PROOF_BASE': base, 'GITHUB_EVENT_NAME': 'pull_request'})
                self.assertEqual(expected, done.returncode, done.stderr)
                self.assertEqual(self.receipt['base'], base)

    def test_a_failed_case_fails_the_job(self):
        done, _ = self.run_script('cat <<\'JSON\'\n' + document('failed') + '\nJSON\n')
        self.assertNotEqual(0, done.returncode)

    def test_a_refusal_fails_the_job_with_its_status(self):
        done, _ = self.run_script('echo \'{"error":{"code":"proof.path_unmapped"}}\'\nexit 3\n')
        self.assertEqual(3, done.returncode)

    def test_capacity_unavailable_with_no_case_can_never_turn_the_job_green(self):
        payload = CapacityReportTest().capacity()
        payload['error']['detail'] = 'not run: capacity unavailable, no case ran'
        body = "cat <<'JSON'\n" + json.dumps(payload) + "\nJSON\nexit 3\n"
        for environment in ({}, {'PROOF_REPORT_ONLY': '1'}):
            done, summary = self.run_script(body, environment)
            self.assertEqual(3, done.returncode, done.stderr)
            self.assertIn('No case ran.', summary)
            self.assertEqual('outcome=failed\n', self.outputs)
            self.assertEqual('failed', self.receipt['outcome'])

    def test_zero_cases_and_a_missing_selected_command_fail_even_with_a_clean_cli_exit(self):
        for result in ({'outcome': 'passed', 'cases': []},
                       {'outcome': 'nothing_to_prove', 'cases': [], 'selected_commands': ['firewall:allow']},
                       {'outcome': 'passed', 'selected_commands': ['firewall:allow', 'firewall:deny'],
                        'cases': [{'command': 'firewall:allow', 'case': 'a', 'verdict': 'passed'}]}):
            done, _ = self.run_script("cat <<'JSON'\n" + json.dumps({'result': result}) + "\nJSON\n")
            self.assertNotEqual(0, done.returncode)

    def test_no_selected_command_passes_without_cases(self):
        done, _ = self.run_script("echo '{\"result\":{\"outcome\":\"nothing_to_prove\",\"cases\":[],\"selected_commands\":[]}}'\n")
        self.assertEqual(0, done.returncode, done.stderr)

    def test_interrupted_receipt_summary_and_output_never_pass_the_real_entrypoint(self):
        for code in (0, 3):
            with self.subTest(code=code):
                payload = {'id': 73, 'status': 'interrupted', 'error': {'code': 'proof.run_interrupted'},
                           'result': {'outcome': 'interrupted', 'selected_commands': ['firewall:allow'],
                                      'cases': [{'command': 'firewall:allow', 'case': 'done', 'verdict': 'passed'}]}}
                done, summary = self.run_script("cat <<'JSON'\n" + json.dumps(payload) + f"\nJSON\nexit {code}\n")
                self.assertEqual(code or 1, done.returncode, done.stderr)
                self.assertIn(f"## Proof run of `{SHA[:12]}`: interrupted", summary)
                self.assertIn('| firewall:allow | done |  | passed |', summary)
                self.assertEqual('outcome=interrupted\n', self.outputs)
                self.assertEqual('interrupted', self.receipt['outcome'])

    def test_nonzero_exit_and_malformed_coverage_never_write_a_passing_receipt(self):
        for cases, code in (([{'command': 'firewall:allow', 'verdict': 'passed'}], 3),
                            ([{'command': 'firewall:allow', 'verdict': 'passed'}, None], 0)):
            with self.subTest(cases=cases, code=code):
                payload = {'result': {'outcome': 'passed', 'selected_commands': ['firewall:allow'], 'cases': cases}}
                done, _ = self.run_script("cat <<'JSON'\n" + json.dumps(payload) + f"\nJSON\nexit {code}\n")
                self.assertEqual(code or 1, done.returncode, done.stderr)
                self.assertEqual('outcome=failed\n', self.outputs)
                self.assertEqual('failed', self.receipt['outcome'])

    def test_a_bad_sha_or_a_missing_cli_fails_before_running(self):
        self.assertNotEqual(0, self.run_script('exit 0\n', {'PROOF_SHA': 'main'})[0].returncode)
        done = subprocess.run(['python3', '-I', str(SCRIPT)], env={'PATH': '/usr/bin:/bin', 'PROOF_SHA': SHA},
                              capture_output=True, text=True, timeout=60)
        self.assertNotEqual(0, done.returncode)
        self.assertIn('orbit CLI', done.stderr)


class CancelTest(unittest.TestCase):
    """A cancelled job must cancel its proof. CI runs 47301293958 and 47345588679 were cancelled, but their proofs 52333 and 52474 kept
    the only proof place: the runner signals only the step's shell, which never passed the signal on, and then killed the orphans."""

    def test_a_cancelled_step_reaches_the_cli_through_the_runner_shell(self):
        for file in ('ci.yml', 'proof-outside.yml'):
            workflow = yaml.safe_load((SCRIPT.parent.parent / '.github/workflows' / file).read_text())
            command, = [step['run'] for step in workflow['jobs']['proof-run']['steps'] if 'bin/ci-proof-run' in step.get('run', '')]
            with self.subTest(workflow=file), tempfile.TemporaryDirectory() as tmp:
                work = Path(tmp)
                (work / 'bin').mkdir()
                (work / 'bin/ci-proof-run').write_text(SCRIPT.read_text())
                orbit = work / 'orbit'
                orbit.write_text(f"""#!/bin/sh
trap 'echo INT > {work}/signal; echo "{{}}"; exit 130' INT
trap 'echo TERM > {work}/signal; exit 143' TERM
touch {work}/started
while :; do sleep 0.1; done
""")
                orbit.chmod(orbit.stat().st_mode | stat.S_IXUSR)
                step = work / 'step.sh'
                step.write_text(command + '\n')
                environment = {'PATH': tmp + os.pathsep + '/usr/bin:/bin', 'PROOF_SHA': SHA, 'GITHUB_RUN_ID': '7', 'GITHUB_RUN_ATTEMPT': '2'}
                # The runner's default step shell; on cancel it sends SIGINT to that shell's process only.
                shell = subprocess.Popen(['bash', '--noprofile', '--norc', '-eo', 'pipefail', str(step)], cwd=tmp, env=environment,
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
                try:
                    for _ in range(200):
                        if (work / 'started').exists():
                            break
                        subprocess.run(['sleep', '0.05'])
                    self.assertTrue((work / 'started').exists())
                    shell.send_signal(proof.signal.SIGINT)
                    shell.wait(timeout=7.5)
                    self.assertEqual('INT\n', (work / 'signal').read_text() if (work / 'signal').exists() else '')
                finally:
                    try:
                        os.killpg(shell.pid, proof.signal.SIGKILL)
                    except ProcessLookupError:
                        pass

    def test_only_the_first_signal_reaches_the_cli_so_a_later_one_cannot_kill_its_cancel(self):
        handlers = {}

        def wait(timeout=None):
            handlers[proof.signal.SIGINT](proof.signal.SIGINT, None)
            handlers[proof.signal.SIGTERM](proof.signal.SIGTERM, None)
            return 130

        child = child_of('{}', wait=wait)
        with patch.object(proof.subprocess, 'Popen', return_value=child), \
                patch.object(proof.signal, 'signal', side_effect=lambda number, handler: handlers.__setitem__(number, handler)):
            proof.run(SHA, 'key', 'orbit')
        child.send_signal.assert_called_once_with(proof.signal.SIGINT)

    def test_a_pull_request_proof_names_its_pull_request_in_the_key(self):
        run = RunTest()
        done, _ = run.run_script('printf "%s\\n" "$*" >&2\ncat <<\'JSON\'\n' + document('passed') + '\nJSON\n', {'PROOF_PULL_REQUEST': '4610'})
        self.assertEqual(0, done.returncode, done.stderr)
        self.assertIn(f'proof:run {SHA} --json --idempotency-key ci-proof.pr-4610.7.2', done.stderr)
        for value in ('0', '46a', '-1', '1' * 11):
            with self.subTest(value=value):
                self.assertNotEqual(0, run.run_script('exit 0\n', {'PROOF_PULL_REQUEST': value})[0].returncode)
        for file in ('ci.yml', 'proof-outside.yml'):
            text = (SCRIPT.parent.parent / '.github/workflows' / file).read_text()
            self.assertIn('PROOF_PULL_REQUEST: ${{ github.event.pull_request.number }}', text)


if __name__ == '__main__':
    unittest.main()
