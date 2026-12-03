"""Exercise the artifact boundary used by Ansible role prerequisites."""
import hashlib
import importlib.util
import json
import os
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
        module = SimpleNamespace(params={'urls': self.urls, 'dest': str(self.dest), self.algorithm: hashlib.new(self.algorithm, b'pinned').hexdigest(),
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
        self.assertEqual(argv[argv.index('--max-time') + 1], '600')
        self.assertEqual(argv[argv.index('--speed-limit') + 1], '10240')
        self.assertEqual(argv[argv.index('--speed-time') + 1], '60')
        run = Run(self, max_seconds=1800)
        run.fetch(serve())
        self.assertEqual(run.calls[0][run.calls[0].index('--max-time') + 1], '1800')

    def test_a_time_limit_out_of_range_is_refused(self):
        for seconds in [5, 29, 7201, 100000]:
            with self.subTest(seconds=seconds):
                run = Run(self, max_seconds=seconds)
                result = run.fetch(serve())
                self.assertTrue(result['failed'])
                self.assertEqual(result['msg'], 'Invalid artifact time limit')
                self.assertEqual(run.calls, [])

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

    def task(self):
        tasks = yaml.safe_load((ROOT / 'ansible/tasks/instance-folder.yml').read_text())
        return next(task for block in tasks if isinstance(block, dict) for task in block.get('block', []) if task.get('name') == 'Fetch the pinned artifacts')

    def test_the_task_retries_a_failure_that_can_pass_and_waits_between_attempts(self):
        task = self.task()
        self.assertEqual(3, task['retries'])
        self.assertEqual(5, task['delay'])
        self.assertEqual('folder_fetched is not failed or not (folder_fetched.retryable | default(false))', task['until'])
        self.assertEqual('folder_fetched', task['register'])

    def test_the_task_hands_the_module_the_mirrors_then_the_pin_and_the_parts_time_limit(self):
        module = self.task()['orbit_artifact']
        self.assertEqual("{{ (item.mirrors | default([])) + [item.url] }}", module['urls'])
        self.assertEqual("{{ item.max_seconds | default(omit) }}", module['max_seconds'])


if __name__ == '__main__':
    unittest.main()
