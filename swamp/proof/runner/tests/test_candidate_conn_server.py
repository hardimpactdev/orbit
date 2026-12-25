"""Unit tests for the `candidate_conn_server` step: the candidate Conn Server mounted over the approved one on the proof node."""
import hashlib
import json
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import fleet as fleet_module  # noqa: E402
import registry  # noqa: E402
import runner  # noqa: E402
import steps  # noqa: E402
from step_ops import candidate_conn_server as conn_server  # noqa: E402

PINNED_SHA = '9191c6445cf1c6e17b4557d176139294a154e5b076964f0933cf80ec70433d08'
COMMIT = 'c' * 40


def identity(sha256=PINNED_SHA, commit=COMMIT, size=42_000_000):
    """The `conn-server.json` the proof node's agent writes after installing the approved manifest entry."""
    return json.dumps({'commit': commit, 'sha256': sha256, 'bytes': size})


class Fleet:
    """Records the node commands and the file copies; `have` says whether the node already holds the tarball, and
    `conn_server` is the node's `conn-server.json` text (None when the node holds no approved Conn Server)."""

    def __init__(self, have=False, fail=None, conn_server=None):
        self.nodes = {'app-dev': {'instance': 'app-dev', 'name': 'app-dev', 'ip': '10.232.2.12'}}
        self.have = have
        self.fail = fail
        self.conn_server = identity() if conn_server is None else conn_server
        self.calls = []
        self.reads = []
        self.puts = []

    def sh(self, node, command, timeout=60, stdin_text=None, read=False):
        words = shlex.split(command)
        if words[:2] == ['cat', '--']:
            self.reads.append((node, words[2], read))
            if not self.conn_server:
                return subprocess.CompletedProcess([], 1, '', 'cat: No such file or directory')
            return subprocess.CompletedProcess([], 0, self.conn_server, '')
        self.calls.append((node, command, stdin_text))
        if words[:2] == ['bash', '-c'] and words[3:4] == ['install'] and self.fail == 'install':
            return subprocess.CompletedProcess([], 1, '', 'tar: bad archive')
        if words[:2] == ['bash', '-c'] and words[3:4] == ['activate'] and self.fail == 'activate':
            return subprocess.CompletedProcess([], 1, '', 'incus: no such profile')
        if command.startswith('mkdir -p') and not self.have:
            return subprocess.CompletedProcess([], 1, '', '')
        return subprocess.CompletedProcess([], 0, '', '')

    def put_file(self, node, local_path, remote_path, timeout=900):
        self.puts.append((node, str(local_path), remote_path))


def build(folder, body=b'candidate'):
    path = Path(folder) / 'conn-server-0.7.3-linux-x64.tar.gz'
    path.write_bytes(body)
    digest = hashlib.sha256(body).hexdigest()
    Path(str(path) + '.sha256').write_text(f'{digest}  {path.name}\n')
    return path, digest


class ApprovedConnServerTest(unittest.TestCase):
    def test_the_node_conn_server_json_is_the_proof_identity(self):
        self.assertEqual(conn_server.approved(identity()),
                         {'commit': COMMIT, 'sha256': PINNED_SHA, 'bytes': 42_000_000})

    def test_no_or_an_unverified_identity_fails_closed(self):
        with self.assertRaisesRegex(steps.Infra, 'no approved Conn Server release'):
            conn_server.approved('')
        with self.assertRaisesRegex(steps.Infra, 'no approved Conn Server release'):
            conn_server.approved('[]')
        for bad in (identity(sha256='short'), identity(commit='main'), identity(size=0), identity(size=True),
                    json.dumps({'commit': COMMIT, 'sha256': PINNED_SHA}), identity(sha256=PINNED_SHA.upper())):
            with self.assertRaisesRegex(steps.Infra, 'not a verified Conn Server identity', msg=bad):
                conn_server.approved(bad)

    def test_the_catalog_is_no_longer_a_conn_server_source(self):
        self.assertFalse(hasattr(conn_server, 'CATALOG'))
        self.assertFalse(hasattr(conn_server, 'pinned'))
        catalog = conn_server.fleet.CHECKOUT / 'crates' / 'core-yaml' / 'core.yaml'
        if catalog.is_file():
            self.assertNotIn('\n  conn-server:\n', catalog.read_text())


class TarballTest(unittest.TestCase):
    def test_the_only_tarball_in_the_default_folder_is_found(self):
        with tempfile.TemporaryDirectory() as folder:
            path, _ = build(folder)
            self.assertEqual(conn_server.find_tarball({}, {}, Path(folder)), path)

    def test_no_tarball_or_two_tarballs_are_refused_with_the_way_to_build_one(self):
        with tempfile.TemporaryDirectory() as folder:
            with self.assertRaisesRegex(steps.Infra, 'found 0'):
                conn_server.find_tarball({}, {}, Path(folder))
            (Path(folder) / 'conn-server-0.7.3-linux-x64.tar.gz').write_bytes(b'a')
            (Path(folder) / 'conn-server-0.7.4-linux-x64.tar.gz').write_bytes(b'b')
            with self.assertRaisesRegex(steps.Infra, 'found 2'):
                conn_server.find_tarball({}, {}, Path(folder))

    def test_an_argument_or_the_environment_names_the_tarball(self):
        with tempfile.TemporaryDirectory() as folder:
            path, _ = build(folder)
            self.assertEqual(conn_server.find_tarball({'tarball': str(path)}, {}), path)
            self.assertEqual(conn_server.find_tarball({}, {conn_server.TARBALL_ENV: str(path)}), path)
            with self.assertRaisesRegex(steps.Infra, 'no candidate tarball'):
                conn_server.find_tarball({'tarball': str(path) + '.missing'}, {})

    def test_the_digest_must_match_the_sidecar_and_differ_from_the_pin(self):
        with tempfile.TemporaryDirectory() as folder:
            path, digest = build(folder)
            self.assertEqual(conn_server.checked_digest(path, {'sha256': PINNED_SHA}), digest)
            self.assertRaisesRegex(steps.Infra, 'proves nothing',
                                   conn_server.checked_digest, path, {'sha256': digest})
            Path(str(path) + '.sha256').write_text('0' * 64 + f'  {path.name}\n')
            self.assertRaisesRegex(steps.Infra, 'does not match', conn_server.checked_digest, path, {'sha256': PINNED_SHA})
            Path(str(path) + '.sha256').unlink()
            self.assertRaisesRegex(steps.Infra, 'missing', conn_server.checked_digest, path, {'sha256': PINNED_SHA})


class SettingsTest(unittest.TestCase):
    def test_a_custom_codex_instance_becomes_a_provider_instances_entry(self):
        text = conn_server.settings_seed({'codex-work': {'driver': 'codex'}})
        self.assertEqual(json.loads(text), {'providerInstances': {'codex-work': {'driver': 'codex'}}})
        self.assertEqual(conn_server.settings_seed(None), '')

    def test_an_unknown_driver_a_bad_ID_or_an_extra_key_is_refused(self):
        for bad in ({'codex-work': {'driver': 'gemini'}}, {'-x': {'driver': 'codex'}},
                    {'codex-work': {'driver': 'codex', 'config': {}}}, {'codex-work': 'codex'}, ['codex-work']):
            with self.assertRaises(steps.Infra, msg=bad):
                conn_server.settings_seed(bad)


class StepTest(unittest.TestCase):
    def run_step(self, fleet, args, folder):
        run = runner.Run(fleet, None, Path(folder) / 'evidence', target='gateway')
        with patch.object(conn_server, 'TARBALL_DIR', Path(folder) / 'tarballs'):
            return run, conn_server.candidate_conn_server(run, args)

    def prepared(self, folder, body=b'candidate'):
        (Path(folder) / 'tarballs').mkdir()
        return build(Path(folder) / 'tarballs', body)

    def test_the_step_is_registered_as_a_global_setup_step_that_binds_its_digest(self):
        definition = registry.table()['candidate_conn_server']
        self.assertEqual((definition.phases, definition.lock, definition.names_node), (('setup',), 'global', True))
        self.assertEqual(definition.binds({'as': 'conn_server'}), ('conn_server.sha256',))
        self.assertEqual(definition.required, frozenset({'as'}))

    def test_it_copies_installs_and_mounts_the_candidate_over_the_approved_conn_server_and_binds_the_digest(self):
        with tempfile.TemporaryDirectory() as folder:
            _, digest = self.prepared(folder)
            fleet = Fleet()
            run, failures = self.run_step(
                fleet, {'as': 'conn_server', 'provider_instances': {'codex-work': {'driver': 'codex'}}}, folder)
            self.assertEqual(failures, [])
            self.assertEqual(run.names['conn_server.sha256'], digest)
            self.assertEqual(fleet.reads, [('app-dev', '/var/lib/orbit/agent/conn-server.json', True)])
            self.assertEqual([(node, remote) for node, _, remote in fleet.puts],
                             [('app-dev', f'/opt/orbit-proof-conn-server/{digest}.tar.gz')])
            install = [call for call in fleet.calls if shlex.split(call[1])[3:4] == ['install']]
            self.assertEqual(len(install), 1)
            words = shlex.split(install[0][1])
            self.assertEqual(words[4:7], ['/opt/orbit-proof-conn-server', digest, words[6]])
            self.assertTrue(words[6].startswith(f'/opt/orbit-proof-conn-server/{digest[:16]}-'))
            self.assertEqual(json.loads(words[7]), {'providerInstances': {'codex-work': {'driver': 'codex'}}})
            self.assertEqual(install[0][2], conn_server.WRAPPER)
            activate = [call for call in fleet.calls if shlex.split(call[1])[3:4] == ['activate']]
            self.assertEqual(shlex.split(activate[0][1])[4:],
                             ['orbit-instances', words[6], f'/opt/orbit-runtime/conn-server/{PINNED_SHA}'])
            # The device goes away again when the case ends, and the evidence names what ran.
            self.assertEqual(len(run.background), 1)
            run.background[0].finish()
            self.assertIn('profile device remove default orbit-proof-conn-server', fleet.calls[-1][1])
            evidence = json.loads((run.evidence / 'candidate-conn-server.json').read_text())
            self.assertEqual(
                (evidence['sha256'], evidence['approved_commit'], evidence['approved_sha256'], evidence['approved_bytes']),
                (digest, COMMIT, PINNED_SHA, 42_000_000))

    def test_a_node_that_holds_the_tarball_is_not_sent_it_again(self):
        with tempfile.TemporaryDirectory() as folder:
            self.prepared(folder)
            fleet = Fleet(have=True)
            self.assertEqual(self.run_step(fleet, {'as': 'conn_server'}, folder)[1], [])
            self.assertEqual(fleet.puts, [])
            install = [call for call in fleet.calls if shlex.split(call[1])[3:4] == ['install']]
            self.assertEqual(shlex.split(install[0][1])[7], '')
            self.assertTrue(shlex.split(install[0][1])[6].endswith('-plain'))

    def test_a_failed_install_or_mount_is_an_infrastructure_failure_and_still_removes_the_device(self):
        for fail in ('install', 'activate'):
            with tempfile.TemporaryDirectory() as folder:
                self.prepared(folder)
                fleet = Fleet(fail=fail)
                run = runner.Run(fleet, None, Path(folder) / 'evidence', target='gateway')
                with patch.object(conn_server, 'TARBALL_DIR', Path(folder) / 'tarballs'):
                    with self.assertRaises(steps.Infra):
                        conn_server.candidate_conn_server(run, {'as': 'conn_server'})
                self.assertEqual(len(run.background), 1, fail)

    def test_the_approved_archive_as_a_candidate_is_refused_before_anything_reaches_the_node(self):
        with tempfile.TemporaryDirectory() as folder:
            _, digest = self.prepared(folder)
            fleet = Fleet(conn_server=identity(sha256=digest))
            with self.assertRaisesRegex(steps.Infra, 'proves nothing'):
                self.run_step(fleet, {'as': 'conn_server'}, folder)
            self.assertEqual((fleet.calls, fleet.puts), ([], []))

    def test_a_node_without_an_approved_conn_server_fails_closed_before_anything_reaches_it(self):
        with tempfile.TemporaryDirectory() as folder:
            self.prepared(folder)
            for text in ('', '{"commit": "main"}'):
                fleet = Fleet(conn_server=text)
                with self.assertRaises(steps.Infra):
                    self.run_step(fleet, {'as': 'conn_server'}, folder)
                self.assertEqual((fleet.calls, fleet.puts), ([], []))


class WrapperTest(unittest.TestCase):
    """The proof folder's `conn-server` runs under /bin/sh with the arguments the unit and `project add` pass."""

    def folder(self, seed):
        folder = tempfile.TemporaryDirectory()
        root = Path(folder.name)
        (root / 'conn-server').write_text(conn_server.WRAPPER)
        (root / 'conn-server').chmod(0o755)
        (root / 'conn-server.candidate').write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
        (root / 'conn-server.candidate').chmod(0o755)
        if seed is not None:
            (root / 'settings.seed.json').write_text(seed)
        return folder, root

    def test_it_seeds_the_settings_once_and_runs_the_candidate_with_every_argument(self):
        folder, root = self.folder('{"providerInstances":{"codex-work":{"driver":"codex"}}}\n')
        with folder:
            base = root / 'state' / 'instance-7'
            args = ['serve', '--host', '127.0.0.1', '--base-dir', str(base), '--label', 'a b']
            done = subprocess.run([str(root / 'conn-server'), *args], capture_output=True, text=True, check=True)
            self.assertEqual(done.stdout.splitlines(), args)
            self.assertEqual(json.loads((base / 'settings.json').read_text())['providerInstances']['codex-work'],
                             {'driver': 'codex'})
            self.assertEqual((base.stat().st_mode & 0o777), 0o700)
            # Settings that exist already are the Conn Server's own: they are left as they are.
            (base / 'settings.json').write_text('{}')
            subprocess.run([str(root / 'conn-server'), *args], capture_output=True, text=True, check=True)
            self.assertEqual((base / 'settings.json').read_text(), '{}')

    def test_without_a_seed_or_a_base_dir_it_only_runs_the_candidate(self):
        folder, root = self.folder(None)
        with folder:
            base = root / 'state'
            subprocess.run([str(root / 'conn-server'), 'serve', '--base-dir', str(base)], check=True,
                           capture_output=True)
            self.assertFalse(base.exists())
        folder, root = self.folder('{}\n')
        with folder:
            done = subprocess.run([str(root / 'conn-server'), '--version'], capture_output=True, text=True, check=True)
            self.assertEqual(done.stdout.strip(), '--version')
            self.assertEqual(list(root.glob('state*')), [])


class FleetPutFileTest(unittest.TestCase):
    def fleet(self, **options):
        return fleet_module.Fleet({'app-dev': {'instance': 'app-dev-1', 'name': 'app-dev', 'ip': '10.232.2.12'}},
                                  incus_project='orbit-instances-nested', **options)

    def test_the_file_is_streamed_through_incus_exec_to_a_temporary_name_then_renamed(self):
        with tempfile.NamedTemporaryFile() as source:
            source.write(b'bytes')
            source.flush()
            with patch.object(fleet_module.subprocess, 'run') as run:
                run.return_value = subprocess.CompletedProcess([], 0, b'', b'')
                self.fleet().put_file('app-dev', source.name, '/opt/x/y.tar.gz')
            argv = run.call_args.args[0]
            self.assertEqual(argv[:5], ['incus', '--project', 'orbit-instances-nested', 'exec', 'app-dev-1'])
            self.assertEqual(argv[-1], '/opt/x/y.tar.gz')
            self.assertIn('cat > "$1.part"', argv[-3])
            self.assertEqual(run.call_args.kwargs['stdin'].name, source.name)

    def test_a_failed_copy_or_an_outer_clone_is_refused(self):
        with tempfile.NamedTemporaryFile() as source:
            with patch.object(fleet_module.subprocess, 'run') as run:
                run.return_value = subprocess.CompletedProcess([], 1, b'', b'no space left')
                with self.assertRaisesRegex(fleet_module.FleetError, 'no space left'):
                    self.fleet().put_file('app-dev', source.name, '/opt/x')
            with patch.object(fleet_module.subprocess, 'run') as run:
                with self.assertRaisesRegex(fleet_module.FleetError, 'outer clone'):
                    self.fleet(outer_clone='orbit-beast-1', outer_project='p').put_file('app-dev', source.name, '/opt/x')
                run.assert_not_called()

    def test_a_read_only_job_never_copies_a_file(self):
        fleet = self.fleet()
        fleet.read_only = True
        with tempfile.NamedTemporaryFile() as source:
            with self.assertRaises(fleet_module.FleetError):
                fleet.put_file('app-dev', source.name, '/opt/x')


if __name__ == '__main__':
    unittest.main()
