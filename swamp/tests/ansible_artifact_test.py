"""Exercise the artifact boundary used by Ansible role prerequisites."""
import hashlib
import importlib.util
import json
import os
import re
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import yaml

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('orbit_artifact', ROOT / 'ansible/library/orbit_artifact.py')
artifact = importlib.util.module_from_spec(spec)
spec.loader.exec_module(artifact)

MIRROR = 'https://mirror.test/pin.deb'
UPSTREAM = 'https://upstream.test/pin.deb'
CODES = json.loads((ROOT / 'ansible/transport-exit-codes.json').read_text())
NOT_FOUND = 'curl: (22) The requested URL returned error: 404'


class Run:
    """One run of the module in a folder of its own, with curl answering as the test says; the folder lives as long as the test."""

    def __init__(self, test, urls=None, existing=None, algorithm='sha256', **params):
        self.pin_body = b'pinned'
        self.folder = Path(test.enterContext(tempfile.TemporaryDirectory()))
        self.dest = self.folder / 'package.deb'
        self.algorithm = algorithm
        self.urls = urls or [MIRROR, UPSTREAM]
        self.params = params
        self.calls = []
        if existing is not None:
            self.dest.write_bytes(existing)

    def fetch(self, curl, check_mode=False):
        """`curl(argv, partial)` writes to the partial file as curl would and returns (exit code, stderr)."""
        def run(argv):
            self.calls.append(argv)
            code, stderr = curl(argv, Path(argv[argv.index('--output') + 1]))
            return code, '', stderr
        module = SimpleNamespace(params={'urls': self.urls, 'dest': str(self.dest), self.algorithm: hashlib.new(self.algorithm, self.pin_body).hexdigest(),
                                         'transport_exit_codes': CODES, **self.params}, check_mode=check_mode, run_command=run)
        return artifact.fetch(module)

    @property
    def urls_called(self):
        return [argv[-1] for argv in self.calls]

    @property
    def content(self):
        return self.dest.read_bytes() if self.dest.exists() else None

    @property
    def partials(self):
        return sorted(path.name for path in self.folder.glob('*.partial'))


def serve(body=b'pinned'):
    """curl that serves the artifact in full, appending to what it resumes."""
    def curl(argv, partial):
        partial.write_bytes(partial.read_bytes() + body)
        return 0, ''
    return curl


def fails(code, body=b'', stderr=''):
    """curl that appends `body` to what it resumes, and fails with the code."""
    def curl(argv, partial):
        partial.write_bytes(partial.read_bytes() + body)
        return code, stderr
    return curl


def answers(*codes, stderr=''):
    """curl that fails with each code in turn, writing nothing."""
    remaining = list(codes)
    return lambda argv, partial: (remaining.pop(0), stderr)


class ArtifactTest(unittest.TestCase):
    def setUp(self):
        # A cached file counts as published when it already has the mode that publication gives, 0644.
        self.addCleanup(os.umask, os.umask(0o022))
        # The run's clock, which a curl that takes time moves on.
        self.clock = [1000.0]
        for name in ['monotonic', 'time']:
            patcher = patch.object(artifact.time, name, side_effect=lambda: self.clock[0])
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_mirror_success_does_not_fetch_upstream(self):
        run = Run(self)
        result = run.fetch(serve())
        self.assertTrue(result['published'])
        self.assertEqual(run.urls_called, [MIRROR])
        self.assertEqual(run.content, b'pinned')
        self.assertEqual(run.partials, [])

    def test_a_failed_candidate_falls_back_to_the_next_in_the_same_run(self):
        for code in [22, 6, 28, 18, 56, 16, 92]:
            with self.subTest(code=code):
                run = Run(self)
                def curl(argv, partial, code=code):
                    return (code, NOT_FOUND) if argv[-1] == MIRROR else serve()(argv, partial)
                result = run.fetch(curl)
                self.assertTrue(result['published'])
                self.assertEqual(run.urls_called, [MIRROR, UPSTREAM])
                self.assertEqual(run.content, b'pinned')

    def test_a_transport_failure_keeps_the_bytes_and_the_next_run_resumes_them(self):
        run = Run(self, urls=[MIRROR])
        def drops(argv, partial):
            self.assertEqual(argv[argv.index('--continue-at') + 1], '-')
            partial.write_bytes(partial.read_bytes() + b'pin')
            return 18, 'curl: (18) transfer closed with 3 bytes remaining to read'
        first = run.fetch(drops)
        self.assertTrue(first['failed'])
        self.assertIsNone(run.content)
        self.assertEqual(len(run.partials), 1)
        self.assertEqual(first['attempts'][0]['bytes'], 3)
        # The task's retry runs the module again: curl is asked to continue, and finds the three bytes already there.
        seen = []
        def resumes(argv, partial):
            seen.append(partial.stat().st_size)
            partial.write_bytes(partial.read_bytes() + b'ned')
            return 0, ''
        second = run.fetch(resumes)
        self.assertTrue(second['published'], second)
        self.assertEqual(seen, [3])
        self.assertEqual(run.content, b'pinned')
        self.assertEqual(run.partials, [])
        self.assertEqual([attempt['bytes'] for attempt in second['attempts']], [6])

    def test_an_http2_stream_or_framing_error_keeps_the_bytes_and_the_next_run_resumes_them(self):
        # GitHub and CDN downloads end mid-transfer with curl 92 (stream reset) or 16 (framing error): resuming what was received is safe.
        for code, said in [(92, 'curl: (92) HTTP/2 stream 1 was not closed cleanly: INTERNAL_ERROR (err 2)'), (16, 'curl: (16) Error in the HTTP2 framing layer')]:
            with self.subTest(code=code):
                run = Run(self, urls=[MIRROR])
                failed = run.fetch(fails(code, b'pin', said))
                self.assertTrue(failed['failed'])
                self.assertTrue(failed['retryable'])
                self.assertEqual(failed['msg'], f'All artifact candidates failed in transport: {MIRROR}: curl exit {code}: {said}')
                self.assertEqual(len(run.partials), 1)
                seen = []
                def resumes(argv, partial, seen=seen):
                    seen.append(partial.stat().st_size)
                    partial.write_bytes(partial.read_bytes() + b'ned')
                    return 0, ''
                self.assertTrue(run.fetch(resumes)['published'])
                self.assertEqual(seen, [3])
                self.assertEqual(run.content, b'pinned')

    def test_the_shared_transport_policy_names_the_http2_errors_beside_the_older_ones(self):
        self.assertEqual(CODES, [5, 6, 7, 16, 18, 22, 28, 35, 52, 55, 56, 92])

    def test_each_url_has_its_own_partial_file_and_never_resumes_another_urls_bytes(self):
        run = Run(self)
        def both_drop(argv, partial):
            partial.write_bytes(partial.read_bytes() + argv[-1].encode()[:4])
            return 18, ''
        run.fetch(both_drop)
        self.assertEqual(len(run.partials), 2)
        starts = {}
        def second_run(argv, partial):
            starts[argv[-1]] = partial.read_bytes()
            return 18, ''
        run.fetch(second_run)
        # Each URL found only the bytes it had written itself.
        self.assertEqual(starts, {MIRROR: b'http', UPSTREAM: b'http'})
        self.assertEqual(len(run.partials), 2)

    def test_the_stale_partials_of_other_candidates_go_when_the_artifact_is_published(self):
        run = Run(self)
        run.fetch(fails(18, b'half'))
        self.assertEqual(len(run.partials), 2)
        # The mirror then serves the whole file: its own partial is replaced, and the other URL's goes with the publication.
        def whole(argv, partial):
            partial.write_bytes(b'pinned')
            return 0, ''
        self.assertTrue(run.fetch(whole)['published'])
        self.assertEqual(run.partials, [])

    def test_a_server_without_byte_ranges_drops_the_partial_so_the_next_run_starts_from_nothing(self):
        run = Run(self, urls=[MIRROR])
        run.fetch(fails(18, b'half'))
        self.assertEqual(len(run.partials), 1)
        failed = run.fetch(answers(33, stderr="curl: (33) HTTP server doesn't seem to support byte ranges. Cannot resume."))
        self.assertTrue(failed['failed'])
        self.assertTrue(failed['retryable'])
        self.assertEqual(run.partials, [])
        self.assertTrue(run.fetch(serve())['published'])

    def test_a_failure_says_whether_a_retry_can_pass(self):
        for code, stderr, passable in [(18, '', True), (28, '', True), (6, '', True), (56, '', True), (35, '', True), (16, '', True), (92, '', True),
                                       (22, 'curl: (22) The requested URL returned error: 503', True), (22, 'curl: (22) The requested URL returned error: 429', True),
                                       (22, 'curl: (22) The requested URL returned error: 408', True),
                                       (22, NOT_FOUND, False), (22, 'curl: (22) The requested URL returned error: 403', False), (22, '', False),
                                       (23, 'curl: (23) Failure writing output to destination', False), (63, '', False), (1, '', False)]:
            with self.subTest(code=code, stderr=stderr):
                run = Run(self, urls=[MIRROR])
                result = run.fetch(answers(code, stderr=stderr))
                self.assertTrue(result['failed'])
                self.assertEqual(result['retryable'], passable)

    def test_one_candidate_that_can_pass_makes_the_failure_retryable(self):
        run = Run(self)
        result = run.fetch(lambda argv, partial: (22, NOT_FOUND) if argv[-1] == MIRROR else (18, ''))
        self.assertTrue(result['retryable'])

    def test_a_failed_fetch_names_every_url_curl_s_exit_code_and_what_it_said(self):
        run = Run(self)
        result = run.fetch(lambda argv, partial: (22, NOT_FOUND) if argv[-1] == MIRROR else (18, 'curl: (18) transfer closed with 100 bytes remaining to read'))
        self.assertEqual(result['msg'], f'All artifact candidates failed in transport: {MIRROR}: curl exit 22: {NOT_FOUND}; '
                                        f'{UPSTREAM}: curl exit 18: curl: (18) transfer closed with 100 bytes remaining to read')

    def test_write_limit_and_unknown_errors_stop_at_once_and_name_the_url_the_code_and_what_curl_said(self):
        for code in [23, 63, 1]:
            with self.subTest(code=code):
                run = Run(self)
                result = run.fetch(fails(code, b'x', 'curl: (23) Failure writing output to destination'))
                self.assertTrue(result['failed'])
                self.assertFalse(result['published'])
                self.assertFalse(result['retryable'])
                self.assertEqual(len(run.calls), 1)
                self.assertIsNone(run.content)
                self.assertEqual(run.partials, [])
                self.assertEqual(result['msg'], f'Artifact download failed without a transport error: curl exit {code} for {MIRROR}: curl: (23) Failure writing output to destination')

    def test_the_time_limit_is_the_parts_and_a_stalled_transfer_ends_early(self):
        run = Run(self)
        run.fetch(serve())
        argv = run.calls[0]
        # The mirror has the run's 600 seconds less the 35 it leaves the pin.
        self.assertEqual(argv[argv.index('--max-time') + 1], '565')
        self.assertEqual(argv[argv.index('--speed-limit') + 1], '10240')
        self.assertEqual(argv[argv.index('--speed-time') + 1], '60')
        run = Run(self, urls=[UPSTREAM], max_seconds=400)
        run.fetch(serve())
        self.assertEqual(run.calls[0][run.calls[0].index('--max-time') + 1], '400')

    def test_a_time_limit_out_of_range_is_refused(self):
        for seconds in [5, 29, 1601, 7201, 100000]:
            with self.subTest(seconds=seconds):
                run = Run(self, max_seconds=seconds)
                result = run.fetch(serve())
                self.assertTrue(result['failed'])
                self.assertEqual(result['msg'], 'Invalid artifact time limit')
                self.assertEqual(run.calls, [])

    def test_the_candidates_of_a_run_share_its_time(self):
        run = Run(self, max_seconds=600)
        def slow_mirror(argv, partial):
            if argv[-1] == MIRROR:
                self.clock[0] += 100
                return 28, 'curl: (28) Operation timed out'
            return serve()(argv, partial)
        result = run.fetch(slow_mirror)
        self.assertTrue(result['published'])
        # The mirror had the 600 seconds less what it leaves the pin, and the pin what the mirror left.
        self.assertEqual([argv[argv.index('--max-time') + 1] for argv in run.calls], ['565', '500'])

    def test_a_failing_mirror_never_takes_the_pins_attempt_and_the_tasks_retries_reach_a_healthy_pin(self):
        # The supported floor: 120 seconds over four runs is 30 a run. The mirror fails in transport after 2 seconds each time it is asked.
        run = Run(self, max_seconds=120 // 4)
        def mirror_down(argv, partial):
            if argv[-1] == MIRROR:
                self.clock[0] += 2
                return 7, 'curl: (7) Failed to connect to mirror.test port 443'
            return serve()(argv, partial)
        results = []
        for _ in range(4):
            results.append(run.fetch(mirror_down))
            if not results[-1].get('failed') or not results[-1]['retryable']:
                break
            self.clock[0] += 5
        self.assertTrue(results[-1]['published'], results)
        self.assertIn(UPSTREAM, run.urls_called)
        self.assertEqual(run.content, b'pinned')
        # A run with room for both: the mirror fails, and the pin still has an attempt in the same run, within the run's time.
        run = Run(self, max_seconds=100)
        started = self.clock[0]
        def mirror_hangs(argv, partial):
            if argv[-1] == MIRROR:
                self.clock[0] += int(argv[argv.index('--max-time') + 1])
                return 28, 'curl: (28) Operation timed out'
            self.clock[0] += 1
            return serve()(argv, partial)
        result = run.fetch(mirror_hangs)
        self.assertTrue(result['published'], result)
        self.assertEqual(run.urls_called, [MIRROR, UPSTREAM])
        self.assertEqual([argv[argv.index('--max-time') + 1] for argv in run.calls], ['65', '35'])
        self.assertLessEqual(self.clock[0] - started, 100)

    def test_a_run_takes_no_more_than_the_phase_has_left_and_none_starts_without_an_attempts_time(self):
        run = Run(self, urls=[UPSTREAM], max_seconds=400, deadline=self.clock[0] + 100)
        result = run.fetch(fails(28, stderr='curl: (28) Operation timed out'))
        self.assertEqual(run.calls[0][run.calls[0].index('--max-time') + 1], '100')
        self.assertTrue(result['retryable'])
        # The phase has 20 seconds left: no download starts, and the task does not retry.
        run = Run(self, urls=[UPSTREAM], max_seconds=400, deadline=self.clock[0] + 20)
        result = run.fetch(serve())
        self.assertTrue(result['failed'])
        self.assertFalse(result['retryable'])
        self.assertEqual(run.calls, [])
        self.assertEqual(result['msg'], 'Artifact download not tried: the phase has 20 seconds left, under the 30 of an attempt')
        # A failure that uses what the phase had left is not retryable either.
        run = Run(self, urls=[UPSTREAM], max_seconds=400, deadline=self.clock[0] + 50)
        def uses_it(argv, partial):
            self.clock[0] += 50
            return 28, 'curl: (28) Operation timed out'
        self.assertFalse(run.fetch(uses_it)['retryable'])
        # A cached artifact is published whatever the phase has left.
        run = Run(self, existing=b'pinned', deadline=self.clock[0] - 1)
        self.assertFalse(run.fetch(serve()).get('failed'))

    def test_a_candidate_that_the_runs_time_leaves_under_thirty_seconds_is_not_tried(self):
        run = Run(self, max_seconds=600)
        def uses_it_all(argv, partial):
            self.clock[0] += 580
            return 28, 'curl: (28) Operation timed out'
        result = run.fetch(uses_it_all)
        self.assertTrue(result['failed'])
        self.assertTrue(result['retryable'])
        self.assertEqual(run.urls_called, [MIRROR])
        self.assertEqual(result['msg'], f'All artifact candidates failed in transport: {MIRROR}: curl exit 28: curl: (28) Operation timed out; '
                                        f'{UPSTREAM}: not tried, the 600 seconds of this run were used')

    def test_a_download_is_never_more_than_the_size_limit_however_many_runs_resume_it(self):
        with patch.object(artifact, 'MAX_FILESIZE', 10):
            # The partial is at the limit: no curl is asked, the bytes go, and no retry can pass.
            run = Run(self, urls=[MIRROR])
            run.fetch(fails(18, b'0123456789'))
            self.assertEqual(len(run.partials), 1)
            at_limit = run.fetch(serve())
            self.assertTrue(at_limit['failed'])
            self.assertFalse(at_limit['retryable'])
            self.assertEqual(at_limit['msg'], f'Artifact download for {MIRROR} is over the 10-byte limit')
            self.assertEqual(len(run.calls), 1)
            self.assertEqual(run.partials, [])
            # Under it, curl is allowed what is left.
            run = Run(self, urls=[MIRROR])
            run.fetch(fails(18, b'0123'))
            run.fetch(fails(18, b'45'))
            self.assertEqual([argv[argv.index('--max-filesize') + 1] for argv in run.calls], ['10', '6'])
            # Whatever curl says, a file that grew past the limit is dropped.
            over = run.fetch(fails(18, b'6789abc'))
            self.assertTrue(over['failed'])
            self.assertFalse(over['retryable'])
            self.assertEqual(run.partials, [])

    def test_the_size_limit_is_the_real_one_in_the_curl_options(self):
        run = Run(self, urls=[MIRROR])
        run.fetch(serve())
        self.assertEqual(run.calls[0][run.calls[0].index('--max-filesize') + 1], str(536870912))

    def test_a_failure_that_cannot_pass_removes_the_bytes_and_one_that_can_keeps_them(self):
        for code, stderr, kept in [(22, NOT_FOUND, False), (22, 'curl: (22) The requested URL returned error: 403', False), (22, '', False),
                                   (22, 'curl: (22) The requested URL returned error: 503', True), (18, '', True), (28, '', True), (92, '', True)]:
            with self.subTest(code=code, stderr=stderr):
                run = Run(self, urls=[MIRROR])
                result = run.fetch(fails(code, b'half', stderr))
                self.assertTrue(result['failed'])
                self.assertEqual(len(run.partials), 1 if kept else 0)

    def test_a_new_pin_never_resumes_onto_the_bytes_of_an_old_one_for_the_same_destination(self):
        run = Run(self, urls=[MIRROR])
        run.pin_body = b'old pin'
        run.fetch(fails(18, b'old pin prefix'))
        self.assertEqual(len(run.partials), 1)
        old_partial = run.partials[0]
        # The destination is named for the tool, not the pin (artifact-fetch.yml): the same URL, another digest.
        run.pin_body = b'pinned'
        seen = []
        def resumes(argv, partial):
            seen.append(partial.stat().st_size)
            partial.write_bytes(partial.read_bytes() + b'pinned')
            return 0, ''
        result = run.fetch(resumes)
        self.assertTrue(result['published'], result)
        self.assertEqual(seen, [0])
        self.assertEqual(run.content, b'pinned')
        self.assertNotIn(old_partial, run.partials)

    def test_the_partials_of_other_pins_and_other_candidates_go_before_a_fetch_starts(self):
        run = Run(self, urls=[MIRROR])
        run.pin_body = b'old pin'
        run.fetch(fails(18, b'x'))
        run.urls = [UPSTREAM]
        run.pin_body = b'pinned'
        run.fetch(fails(18, b'y'))
        # Only the partial of the pin and URL now asked for is there.
        self.assertEqual(len(run.partials), 1)

    def test_corrupt_mirror_never_fetches_upstream_or_publishes_and_drops_its_bytes(self):
        run = Run(self)
        result = run.fetch(serve(b'corrupt'))
        self.assertTrue(result['failed'])
        self.assertFalse(result['attempts'][0]['checksum_valid'])
        self.assertFalse(result['retryable'])
        self.assertEqual(len(run.calls), 1)
        self.assertIsNone(run.content)
        self.assertEqual(run.partials, [])
        self.assertEqual(result['msg'], f'Artifact SHA256 mismatch for {MIRROR}')

    def test_integrity_failure_preserves_existing_destination(self):
        run = Run(self, existing=b'old')
        result = run.fetch(serve(b'corrupt'))
        self.assertTrue(result['failed'])
        self.assertEqual(len(run.calls), 1)
        self.assertEqual(run.content, b'old')

    def test_tool_manager_sha512_fetches_keep_transport_only_fallback_and_integrity(self):
        run = Run(self, algorithm='sha512')
        result = run.fetch(lambda argv, partial: (22, NOT_FOUND) if argv[-1] == MIRROR else serve()(argv, partial))
        self.assertTrue(result['published'])
        self.assertEqual(len(run.calls), 2)
        self.assertEqual(run.content, b'pinned')
        run = Run(self, existing=b'old', algorithm='sha512')
        result = run.fetch(serve(b'corrupt'))
        self.assertTrue(result['failed'])
        self.assertEqual(len(run.calls), 1)
        self.assertEqual(run.content, b'old')
        run = Run(self, existing=b'pinned', algorithm='sha512')
        self.assertFalse(run.fetch(serve())['changed'])
        self.assertEqual(run.calls, [])

    def test_local_publication_failure_stops_and_leaves_no_destination(self):
        run = Run(self)
        with patch.object(artifact.os, 'replace', side_effect=OSError('write failed')):
            result = run.fetch(serve())
        self.assertTrue(result['failed'])
        self.assertFalse(result['retryable'])
        self.assertEqual(len(run.calls), 1)
        self.assertIsNone(run.content)

    def test_matching_cache_makes_no_download_or_change(self):
        run = Run(self, existing=b'pinned')
        result = run.fetch(serve())
        self.assertFalse(result['changed'])
        self.assertEqual(run.calls, [])
        self.assertEqual(run.content, b'pinned')

    def test_check_mode_downloads_nothing(self):
        run = Run(self)
        self.assertTrue(run.fetch(serve(), check_mode=True)['changed'])
        self.assertEqual(run.calls, [])


class FolderFetchTaskTest(unittest.TestCase):
    """The shared folder's fetch task retries through the tool's own keywords, for a failure that can pass, and no more."""

    ROLES_PHASE_SECONDS = 1800

    def task(self):
        tasks = yaml.safe_load((ROOT / 'ansible/tasks/instance-folder.yml').read_text())
        return next(task for block in tasks if isinstance(block, dict) for task in block.get('block', []) if task.get('name') == 'Fetch the pinned artifacts')

    def test_the_task_retries_a_failure_that_can_pass_and_waits_between_attempts(self):
        task = self.task()
        self.assertEqual('{{ folder_fetch_retries }}', task['retries'])
        self.assertEqual('{{ folder_fetch_delay }}', task['delay'])
        self.assertEqual({'folder_fetch_retries': 3, 'folder_fetch_delay': 5, 'folder_fetch_seconds': 600, 'folder_fetch_reserve': 300}, task['vars'])
        self.assertEqual('folder_fetched is not failed or not (folder_fetched.retryable | default(false))', task['until'])
        self.assertEqual('folder_fetched', task['register'])

    def test_the_task_hands_the_module_the_mirrors_then_the_pin_and_a_share_of_the_parts_budget(self):
        module = self.task()['orbit_artifact']
        self.assertEqual("{{ (item.mirrors | default([])) + [item.url] }}", module['urls'])
        self.assertEqual("{{ ((item.max_seconds | default(folder_fetch_seconds)) / (folder_fetch_retries + 1)) | int }}", module['max_seconds'])
        self.assertEqual("{{ (orbit_phase_end | int) - folder_fetch_reserve }}", module['deadline'])

    def budgets(self):
        recipe = json.loads((ROOT.parent / 'apps/gateway/resources/machine-software/core.yaml').read_text())
        parts = {**recipe['instances']['runtime'], **recipe['instances']['agent']}
        return {name: part['max_seconds'] for name, part in parts.items() if 'max_seconds' in part}

    def test_the_worst_case_of_a_part_fits_the_roles_phase_of_an_instance_host(self):
        vars = self.task()['vars']
        runs = vars['folder_fetch_retries'] + 1
        delays = vars['folder_fetch_retries'] * vars['folder_fetch_delay']
        # The recipe's ceiling (RecipeLoader::MaxFetchSeconds), the phase's bound (NodeDesiredConvergeInput::InstanceHostRolesSeconds) and
        # the default of a part without a budget all hold with the delays between the runs, and each run still has the time of a try.
        loader = (ROOT.parent / 'apps/gateway/app/Infrastructure/MachineSoftware/RecipeLoader.php').read_text()
        ceiling = int(re.search(r'const int MaxFetchSeconds = (\d+);', loader).group(1))
        floor = int(re.search(r'const int MinFetchSeconds = (\d+);', loader).group(1))
        phase = int(re.search(r'const int InstanceHostRolesSeconds = (\d+);', (ROOT.parent / 'apps/gateway/app/Domain/Nodes/NodeDesiredConvergeInput.php').read_text()).group(1))
        self.assertEqual(self.ROLES_PHASE_SECONDS, phase)
        self.assertLessEqual(ceiling + delays, phase)
        self.assertLessEqual(vars['folder_fetch_seconds'] + delays, phase)
        self.assertGreaterEqual(floor // runs, artifact.MIN_ATTEMPT_SECONDS)
        self.assertGreaterEqual(vars['folder_fetch_seconds'] // runs, artifact.MIN_ATTEMPT_SECONDS)
        self.assertLessEqual(ceiling // runs, 1600)
        for name, seconds in self.budgets().items():
            with self.subTest(part=name):
                self.assertTrue(floor <= seconds <= ceiling)
                self.assertLessEqual(runs * (seconds // runs) + delays, phase)

    def test_a_cold_hosts_parts_together_fit_the_roles_phase_and_leave_room_for_what_follows(self):
        # A cold host: no part is cached, and every attempt of every part hangs until curl's `--max-time`, the worst case. The roles
        # phase already spent 300 seconds before the shared folders (images, packages). Each part runs as the task runs it: four runs at
        # most, five seconds apart, while the module says a retry can pass.
        vars = self.task()['vars']
        recipe = json.loads((ROOT.parent / 'apps/gateway/resources/machine-software/core.yaml').read_text())
        parts = [part for folder in ['runtime', 'agent'] for part in recipe['instances'][folder].values()]
        clock = [0.0]
        phase_end = clock[0] + self.ROLES_PHASE_SECONDS
        clock[0] += 300
        # The room the phase keeps after the fetches (the task's own value is checked above).
        reserve = vars.get('folder_fetch_reserve', 300)
        deadline = phase_end - reserve
        with patch.object(artifact.time, 'monotonic', side_effect=lambda: clock[0]), patch.object(artifact.time, 'time', side_effect=lambda: clock[0]):
            for index, part in enumerate(parts):
                with tempfile.TemporaryDirectory() as folder:
                    def hangs(argv):
                        clock[0] += int(argv[argv.index('--max-time') + 1])
                        return 28, '', 'curl: (28) Operation timed out'
                    module = SimpleNamespace(check_mode=False, run_command=hangs, params={
                        'urls': (part.get('mirrors') or []) + [f'https://example.test/{index}'], 'dest': f'{folder}/part', 'sha256': '0' * 64,
                        'transport_exit_codes': CODES, 'deadline': deadline,
                        'max_seconds': int(part.get('max_seconds', vars['folder_fetch_seconds']) / (vars['folder_fetch_retries'] + 1))})
                    for attempt in range(vars['folder_fetch_retries'] + 1):
                        result = artifact.fetch(module)
                        if not result.get('failed') or not result['retryable']:
                            break
                        if attempt < vars['folder_fetch_retries']:
                            clock[0] += vars['folder_fetch_delay']
        # The fetches end by the deadline, give or take one delay, and leave the unpacking and installers their reserve inside the phase.
        self.assertLessEqual(clock[0], deadline + vars['folder_fetch_delay'])
        self.assertGreaterEqual(phase_end - clock[0], reserve - vars['folder_fetch_delay'])

    def test_the_phase_clock_starts_before_the_roles_and_in_the_role_adds_node_step(self):
        converge = yaml.safe_load((ROOT / 'ansible/operation-node-converge.yml').read_text())
        tasks = next(play for play in converge if play.get('name') == 'Reconcile recorded Node state')['tasks']
        names = [task['name'] for task in tasks]
        clock = tasks[names.index('Start the clock of the roles phase')]
        self.assertLess(names.index('Start the clock of the roles phase'), names.index('Reconcile selected recorded roles'))
        self.assertEqual('tasks/phase-clock.yml', clock['ansible.builtin.include_tasks']['file'])
        self.assertEqual('{{ intent.roles_seconds | default(900) }}', clock['vars']['phase_seconds'])
        role_add = yaml.safe_load((ROOT / 'ansible/operation-node-role-add.yml').read_text())
        node = next(play for play in role_add if play.get('tags') == ['node'] and play.get('hosts') == 'role_node')
        self.assertEqual('tasks/phase-clock.yml', node['tasks'][0]['ansible.builtin.import_tasks'])
        self.assertEqual({'phase_seconds': 900}, node['tasks'][0]['vars'])

    def test_the_rust_toolchain_has_a_budget_whose_runs_still_have_time_to_move_the_tarball(self):
        budget = self.budgets()['rust']
        per_run = budget // (self.task()['vars']['folder_fetch_retries'] + 1)
        # 211 MB: the four runs together move it at about 140 KB/s, and a resumed run is not cut at the end of the first's time.
        self.assertEqual(1600, budget)
        self.assertEqual(400, per_run)
        self.assertGreaterEqual(budget, 1500)


if __name__ == '__main__':
    unittest.main()
