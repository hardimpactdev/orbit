"""Unit tests for the relay proof's same-seed fixture (step_ops/relay_seed.py), without a clone."""
import hashlib
import io
import json
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

RUNNER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(RUNNER_DIR))

import registry  # noqa: E402
import steps  # noqa: E402,F401
from step_ops import relay_seed as rs  # noqa: E402

HEAD = 'a' * 40
OTHER = 'b' * 40


def release(path, top='conn-server-0.8.0-linux-x64', extra=()):
    """A release tarball laid out as tools/release-tarball.mjs makes it."""
    with tarfile.open(path, 'w:gz') as archive:
        def add(name, data=b'', kind=tarfile.REGTYPE, link=''):
            info = tarfile.TarInfo(name)
            info.type, info.linkname, info.size, info.mode = kind, link, len(data), 0o755
            archive.addfile(info, io.BytesIO(data) if kind == tarfile.REGTYPE else None)
        add(top, kind=tarfile.DIRTYPE)
        add(f'{top}/conn-server', b'\x7fELF station')
        add(f'{top}/chrome.json', b'{}')
        add(f'{top}/sdk-host', kind=tarfile.DIRTYPE)
        add(f'{top}/sdk-host/index.mjs', b'export {}')
        add(f'{top}/sdk-host/node_modules', kind=tarfile.DIRTYPE)
        add(f'{top}/sdk-host/node_modules/.bin', kind=tarfile.DIRTYPE)
        add(f'{top}/sdk-host/node_modules/.bin/sdk', kind=tarfile.SYMTYPE, link='../sdk/cli.js')
        for name, data in extra:
            add(name, data)
    return path


class PureChecks(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)

    def test_version_commit_and_pinned_version(self):
        self.assertEqual(rs.version_commit(f'commit={HEAD}\nbuilt=x\n'), HEAD)
        for bad in ('commit=unknown\n', '', f'commit={HEAD[:12]}\n', 'built=x\n'):
            self.assertIsNone(rs.version_commit(bad))
        core = ('tools:\n  conn-server:\n    proofs: [agent-execution]\n    version: "0.7.3"\n'
                '  claude-code:\n    version: "2.1.346"\n')
        self.assertEqual(rs.pinned_conn_version(core), '0.7.3')
        with self.assertRaises(ValueError):
            rs.pinned_conn_version('  claude-code:\n    version: "2.1.346"\n')

    def test_the_repository_pins_a_conn_server_version(self):
        self.assertRegex(rs.pinned_conn_version(rs.CORE_YAML.read_text()), r'^\d+\.\d+\.\d+')

    def test_sha256_file_value(self):
        digest = '0' * 64
        self.assertEqual(rs.sha256_file_value(f'{digest}  r.tar.gz\n', 'r.tar.gz'), digest)
        self.assertEqual(rs.sha256_file_value(f'{digest} *r.tar.gz\n', 'r.tar.gz'), digest)
        self.assertIsNone(rs.sha256_file_value(f'{digest}  other.tar.gz\n', 'r.tar.gz'))
        self.assertIsNone(rs.sha256_file_value(f'{digest}  r.tar.gz\n{digest}  r.tar.gz\n', 'r.tar.gz'))
        self.assertIsNone(rs.sha256_file_value('xyz  r.tar.gz\n', 'r.tar.gz'))

    def test_tarball_tree_strips_the_top_folder(self):
        entries, top = rs.tarball_tree(release(self.dir / 'r.tar.gz'))
        self.assertEqual(top, 'conn-server-0.8.0-linux-x64')
        self.assertEqual(entries['./conn-server'], 'f:' + hashlib.sha256(b'\x7fELF station').hexdigest())
        self.assertEqual(entries['./sdk-host/node_modules/.bin/sdk'], 'l:../sdk/cli.js')
        self.assertEqual(set(entries), {'./conn-server', './chrome.json', './sdk-host/index.mjs',
                                        './sdk-host/node_modules/.bin/sdk'})

    def test_tarball_tree_refuses_bad_layouts(self):
        cases = {
            'two top folders': [('other/file', b'x')],
            'unsafe path': [('conn-server-0.8.0-linux-x64/../evil', b'x')],
        }
        for name, extra in cases.items():
            with self.subTest(name), self.assertRaises(ValueError):
                rs.tarball_tree(release(self.dir / f'{name}.tar.gz', extra=extra))
        path = self.dir / 'no-sdk.tar.gz'
        with tarfile.open(path, 'w:gz') as archive:
            info = tarfile.TarInfo('conn-server-0.8.0-linux-x64/conn-server')
            archive.addfile(info, io.BytesIO(b''))
        with self.assertRaisesRegex(ValueError, 'sdk-host/index.mjs'):
            rs.tarball_tree(path)

    def test_the_container_listing_matches_the_tarball_tree(self):
        # The same tree two ways: from the tarball, and as LIST_TREE lists it after tar extracts it with its top
        # folder stripped, as the agent's install and INSTALL do.
        tarball = release(self.dir / 'r.tar.gz')
        want, _ = rs.tarball_tree(tarball)
        out = self.dir / 'installed'
        out.mkdir()
        subprocess.run(['tar', '-xzf', str(tarball), '-C', str(out), '--strip-components=1'], check=True)
        listed = subprocess.run(['sh', '-c', rs.LIST_TREE, 'sh', str(out)], capture_output=True, text=True,
                                check=True).stdout
        got = rs.listing_tree(listed)
        self.assertEqual(got, want)
        self.assertEqual(rs.tree_digest(got), rs.tree_digest(want))
        (out / 'sdk-host' / 'index.mjs').write_text('changed')
        changed = rs.listing_tree(subprocess.run(['sh', '-c', rs.LIST_TREE, 'sh', str(out)], capture_output=True,
                                                 text=True, check=True).stdout)
        problems = rs.tree_problems('copy', changed, want)
        self.assertEqual(len(problems), 1)
        self.assertIn('1 changed (./sdk-host/index.mjs)', problems[0])

    def test_listing_refuses_unreadable_lines(self):
        for bad in ('F nothex  ./x', 'F ' + '0' * 64 + '  x', 'L ./x', 'junk'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                rs.listing_tree(bad)

    def test_stage_problems(self):
        tarball = release(self.dir / 'conn-server-0.8.0-linux-x64.tar.gz')
        name = tarball.name
        good = {name: tarball, f'{name}.sha256': f'{rs.sha256_path(tarball)}  {name}\n'.encode(),
                'COMMIT': f'{HEAD}\n'.encode()}
        self.assertEqual(rs.stage_problems(good, HEAD), ([], name))
        self.assertIn('not HEAD', rs.stage_problems(good, OTHER)[0][0])
        bad_sha = dict(good, **{f'{name}.sha256': f'{"0" * 64}  {name}\n'.encode()})
        self.assertIn('does not match', rs.stage_problems(bad_sha, HEAD)[0][0])
        no_sha = {k: v for k, v in good.items() if not k.endswith('.sha256')}
        self.assertIn('names no digest', rs.stage_problems(no_sha, HEAD)[0][0])
        two = dict(good, **{'conn-server-0.9.0-linux-x64.tar.gz': tarball})
        self.assertIn('2 Station releases', rs.stage_problems(two, HEAD)[0][0])

    def test_convergence_problems(self):
        running = {'gateway': 'g' * 64, 'app-dev': 'a' * 64, 'app-prod': 'a' * 64}
        ok = (HEAD, f'commit={HEAD}\n', f'commit={HEAD}\n', 'g' * 64, 'a' * 64, running)
        self.assertEqual(rs.convergence_problems(*ok), [])
        stale = rs.convergence_problems(HEAD, f'commit={OTHER}\n', f'commit={HEAD}\n', 'g' * 64, 'a' * 64, running)
        self.assertEqual(stale, ['the Gateway runtime VERSION commit is not HEAD'])
        old_agent = dict(running, **{'app-dev': 'c' * 64})
        problems = rs.convergence_problems(HEAD, f'commit={HEAD}\n', f'commit={HEAD}\n', 'g' * 64, 'a' * 64,
                                           old_agent)
        self.assertEqual(problems, ['the running agent on app-dev is not the published agent binary'])
        self.assertEqual(len(rs.convergence_problems(HEAD, '', '', 'g' * 64, 'a' * 64, {})), 5)

    def test_the_ask_rule_is_the_proof_rule(self):
        self.assertIn('"Bash(cat /tmp/orbit-proof-approval-:*)"', rs.ASK_RULE)
        self.assertIn('"Bash(cat /tmp/orbit-proof-approval-*)"', rs.ASK_RULE)
        self.assertTrue(rs.ASK_RULE.endswith('}}\n'))


class Steps(unittest.TestCase):
    def test_seed_releases_only_its_own_repository_after_verified_upload(self):
        for created, valid in ((201, True), (200, True), (201, False)):
            with self.subTest(created=created, valid=valid), tempfile.TemporaryDirectory() as folder:
                stage = Path(folder)
                tarball = release(stage / 'conn-server-0.8.0-linux-x64.tar.gz')
                (stage / 'COMMIT').write_text(HEAD)
                (stage / (tarball.name + '.sha256')).write_text(f'{rs.sha256_path(tarball)}  {tarball.name}')
                tree, _ = rs.tarball_tree(tarball)
                archive = {'sha256': 'd' * 64, 'name': 'seed-test', 'bytes': 1234}
                run = mock.Mock(names={}, background=[], calls=0, relays={'relay': {}})
                run.fleet.gateway_url = 'http://10.232.2.11:8080'
                calls = []
                slug = None

                def api(call, **kwargs):
                    nonlocal slug
                    calls.append((call['method'], call['path']))
                    if call['method'] == 'POST':
                        slug = call['body']['slug']
                        self.assertRegex(slug, r'^proof-relay-seed-[a-f0-9]{6}$')
                        return {'status': created, 'body': {'data': {'slug': slug}}}
                    if call['method'] == 'DELETE':
                        return {'status': 202, 'operation': {'status': 'succeeded'}} if 'instances/' in call['path'] else {'status': 200}
                    return {'status': 200, 'body': {'data': [{'project': slug,
                                                              'kind': 'development', 'default': True, 'id': 9}]}}

                def instance(run, args):
                    run.names[args['as'] + '.container'] = 'source'
                    return []

                def shell(node, command, **kwargs):
                    if '/seed-archives' in command:
                        calls.append(('POST', '/api/v1/seed-archives'))
                        digest = archive['sha256'] if valid else 'c' * 64
                        return mock.Mock(returncode=0, stdout=digest + '\n' + json.dumps({'data': archive}) + '\n201')
                    return mock.Mock(returncode=0)

                run.fleet.api.side_effect = api
                run.fleet.sh.side_effect = shell
                with (mock.patch.object(rs, 'STAGE', stage), mock.patch.object(rs, '_head', return_value=HEAD),
                      mock.patch.object(rs, '_convergence', return_value=([], {})),
                      mock.patch.object(steps, 'instance_fixture', side_effect=instance) as create,
                      mock.patch.object(rs, '_project', return_value='orbit-instances'),
                      mock.patch.object(rs, '_push_to_node'), mock.patch.object(rs, '_in_container', return_value=mock.Mock(returncode=0)),
                      mock.patch.object(rs, '_station_facts', return_value=(tree, rs.pinned_conn_version(rs.CORE_YAML.read_text()),
                                                                            None, rs.sha256_bytes(rs.ASK_RULE.encode())))):
                    if created == 200 or not valid:
                        with self.assertRaisesRegex(steps.Infra, 'freshly created' if created == 200 else 'exported digest'):
                            rs.relay_seed(run, {'relay': 'relay'})
                        self.assertNotIn('relay.seed', run.names)
                        self.assertFalse(any(method == 'DELETE' for method, _ in calls))
                        if created == 200:
                            create.assert_not_called()
                        else:
                            self.assertTrue(any(isinstance(item, steps.ProjectCleanup) for item in run.background))
                    else:
                        self.assertEqual(rs.relay_seed(run, {'relay': 'relay'}), [])
                        self.assertEqual(run.names['relay.seed'], archive)
                        self.assertEqual(calls[-2:], [('DELETE', '/api/v1/instances/9'),
                                                      ('DELETE', f'/api/v1/projects/{slug}')])
                        self.assertIn(('POST', '/api/v1/seed-archives'), calls[:-2])
                        self.assertFalse(any(isinstance(item, steps.ProjectCleanup) for item in run.background))

    def test_registration(self):
        table = registry.table()
        seed, verify = table['relay_seed'], table['relay_verify']
        self.assertEqual((seed.phases, seed.required, seed.lock), (('setup',), frozenset({'relay'}), 'global'))
        self.assertEqual(seed.binds({'relay': 'relay'}), ('relay.seed',))
        self.assertEqual((verify.phases, verify.required, verify.lock),
                         (('setup', 'act', 'expect'), frozenset({'relay', 'instance'}), 'read'))

    def verify(self, entries, link='0.7.3', station='s' * 64, ask=None, convergence=()):
        state = {'seed': {'commit': HEAD, 'entries': {'./conn-server': 'f:' + 's' * 64}, 'tree_sha256': 'x',
                          'pinned_version': '0.7.3', 'station_sha256': 's' * 64,
                          'ask_sha256': rs.sha256_bytes(rs.ASK_RULE.encode())}}
        ask = ask or state['seed']['ask_sha256']
        run = mock.Mock(calls=0)
        with mock.patch.object(rs.rr, '_state', return_value=state), \
                mock.patch.object(rs.rr, '_container', return_value='task-9-abc'), \
                mock.patch.object(rs.rr, '_evidence'), \
                mock.patch.object(rs, '_head', return_value=HEAD), \
                mock.patch.object(rs, '_project', return_value='orbit-instances'), \
                mock.patch.object(rs, '_convergence', return_value=(list(convergence), {})), \
                mock.patch.object(rs, '_station_facts', return_value=(entries, link, station, ask)):
            return registry.table()['relay_verify'].function(run, {'relay': 'relay', 'instance': '9'})

    def test_verify_passes_only_on_the_staged_station_and_rule(self):
        same = {'./conn-server': 'f:' + 's' * 64}
        self.assertEqual(self.verify(same), [])
        self.assertTrue(any('differs' in p for p in self.verify({'./conn-server': 'f:' + 't' * 64})))
        self.assertTrue(any('current links' in p for p in self.verify(same, link='0.8.0')))
        self.assertTrue(any('running Station' in p for p in self.verify(same, station=None)))
        self.assertTrue(any('ask rule' in p for p in self.verify(same, ask='0' * 64)))
        self.assertEqual(self.verify(same, convergence=['the running agent on app-dev is not the published agent '
                                                         'binary']),
                         ['the running agent on app-dev is not the published agent binary'])

    def test_verify_refuses_without_a_seed(self):
        with mock.patch.object(rs.rr, '_state', return_value={}), self.assertRaises(steps.Infra):
            registry.table()['relay_verify'].function(mock.Mock(), {'relay': 'relay', 'instance': '9'})


if __name__ == '__main__':
    unittest.main()
