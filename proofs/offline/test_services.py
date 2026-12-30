"""The services a proof puts beside a Hub: they answer what they claim to, and refuse what a real one would."""
import base64
import hashlib
import io
import json
import sqlite3
import tarfile
import tempfile
import threading
import time
import unittest
from pathlib import Path

from fixtures import load, served

cadvisor = load('legacy_cadvisor')
github = load('github_app')
outside = load('outside')
pusher = load('pusher')
stub = load('stub')


class StubTest(unittest.TestCase):
    def test_the_first_fitting_route_answers_and_a_new_file_counts_at_once(self):
        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder) / 'routes.json'
            file.write_text(json.dumps({'GET /a?b=1': {'body': 'exact'}, 'GET /a': {'status': 201, 'body': {'x': 1}},
                                        'POST /a': {'status': 409, 'headers': {'X-Proof': 'yes'}}}))
            with served(stub.handler(file, [], threading.Lock())) as client:
                self.assertEqual(client.ask('GET', '/a?b=1'), (200, b'exact'))
                self.assertEqual(client.ask('GET', '/a?b=2'), (201, {'x': 1}))
                self.assertEqual(client.ask('POST', '/a', b'secret body', {'Authorization': 'secret'}), (409, {}))
                self.assertEqual(client.ask('GET', '/other')[0], 404)
                file.write_text(json.dumps({'*': {'status': 503}}))
                self.assertEqual(client.ask('GET', '/a')[0], 503)
                _, seen = client.ask('GET', '/__stub/requests')
        self.assertEqual([(r['method'], r['path']) for r in seen['requests']],
                         [('GET', '/a?b=1'), ('GET', '/a?b=2'), ('POST', '/a'), ('GET', '/other'), ('GET', '/a')])
        self.assertNotIn('secret', json.dumps(seen))


class GitHubTest(unittest.TestCase):
    def jwt(self, issuer='77'):
        part = lambda value: base64.urlsafe_b64encode(json.dumps(value).encode()).decode().rstrip('=')
        return {'Authorization': f"Bearer {part({'alg': 'RS256'})}.{part({'iss': issuer})}.c2ln"}

    def test_it_answers_the_app_only_to_a_jwt_and_lists_who_asked(self):
        with served(github.handler('PEM', github.Seen())) as client:
            for headers in ({}, {'Authorization': 'Bearer one-part'}, {'Authorization': 'Bearer a.!.c'}):
                self.assertEqual(client.ask('GET', '/app', headers=headers)[0], 401, headers)
            self.assertEqual(client.ask('GET', '/app', headers=self.jwt())[1]['id'], github.APP_ID)
            self.assertEqual(len(client.ask('GET', '/app/installations', headers=self.jwt('78'))[1]), 2)
            self.assertEqual(client.ask('POST', '/app-manifests/other-code/conversions', {})[0], 404)
            status, app = client.ask('POST', '/app-manifests/fixture-code/conversions', {})
            self.assertEqual((status, app['pem'], app['webhook_secret']), (201, 'PEM', github.WEBHOOK_SECRET))
            runs = f'/repositories/{github.SOURCE_REPOSITORY}/actions/runs?head_sha={"c" * 40}'
            self.assertEqual(client.ask('GET', runs)[1]['total_count'], 0)
            seen = client.ask('GET', '/__stub/seen')[1]
        self.assertEqual((seen['issuers'], seen['heads']), (['77', '78'], ['c' * 40]))
        self.assertEqual(seen['hits']['/app-manifests/fixture-code/conversions'], 1)
        self.assertNotIn('PEM', json.dumps(seen))
        self.assertNotIn(github.WEBHOOK_SECRET, json.dumps(seen))


class BucketTest(unittest.TestCase):
    TARGET = '/proof-documents/orbit-project-documents/a%20b?list-type=2&prefix=x%2Fy'

    def headers(self, method='PUT', target=TARGET, body=b'content', at=None, **changes):
        at = at or time.time()
        names = ['host', 'x-amz-content-sha256', 'x-amz-date']
        headers = {'host': 'storage.proof.example:8446', 'x-amz-content-sha256': hashlib.sha256(body).hexdigest(),
                   'x-amz-date': time.strftime('%Y%m%dT%H%M%SZ', time.gmtime(at))}
        path, _, query = target.partition('?')
        scope = (headers['x-amz-date'][:8], 'nl-ams1')
        value = outside.signature(method, path, query, headers, headers['x-amz-content-sha256'], scope, names)
        headers['Authorization'] = (f'AWS4-HMAC-SHA256 Credential={outside.ACCESS_KEY}/{scope[0]}/nl-ams1/s3/aws4_request, '
                                    f"SignedHeaders={';'.join(names)}, Signature={value}")
        return {**headers, **changes}

    def test_the_signature_is_the_one_amazon_documents(self):
        # The GET Object example of "Signature Calculations for the Authorization Header" in the S3 API reference.
        headers = {'host': 'examplebucket.s3.amazonaws.com', 'range': 'bytes=0-9', 'x-amz-date': '20130524T000000Z',
                   'x-amz-content-sha256': hashlib.sha256(b'').hexdigest()}
        kept, outside.SECRET_KEY = outside.SECRET_KEY, 'wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY'
        try:
            found = outside.signature('GET', '/test.txt', '', headers, headers['x-amz-content-sha256'],
                                      ('20130524', 'us-east-1'), ['host', 'range', 'x-amz-content-sha256', 'x-amz-date'])
        finally:
            outside.SECRET_KEY = kept
        self.assertEqual(found, 'f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41')

    def test_a_request_counts_only_as_it_was_signed(self):
        headers = self.headers()
        self.assertTrue(outside.signed('PUT', self.TARGET, headers, b'content'))
        wrong = [('GET', self.TARGET, headers, b'content'), ('PUT', self.TARGET + 'z', headers, b'content'),
                 ('PUT', self.TARGET.replace('a%20b', 'a%20c'), headers, b'content'), ('PUT', self.TARGET, headers, b'other'),
                 ('PUT', self.TARGET, self.headers(host='elsewhere.example'), b'content'),
                 ('PUT', self.TARGET, self.headers(at=time.time() - 1000), b'content'),
                 ('PUT', self.TARGET, {**headers, 'Authorization': headers['Authorization'].replace('proof-access', 'someone-else')}, b'content'),
                 ('PUT', self.TARGET, {**headers, 'Authorization': headers['Authorization'].replace('host;', '')}, b'content'),
                 ('PUT', self.TARGET, {**headers, 'Authorization': 'Bearer x'}, b'content'), ('PUT', self.TARGET, {}, b'content')]
        for ask in wrong:
            self.assertFalse(outside.signed(*ask), ask[:2])

    def test_objects_come_back_as_they_went_in_and_a_refused_method_changes_nothing(self):
        with tempfile.TemporaryDirectory() as folder:
            kept, outside.ROOT = outside.ROOT, Path(folder)
            try:
                with served(outside.Bucket) as client:
                    def ask(method, target, body=b''):
                        headers = self.headers(method, target, body)
                        return client.ask(method, target, body or None, headers)

                    key = '/proof-documents/orbit-project-documents/1'
                    self.assertEqual(ask('GET', key)[0], 404)
                    self.assertEqual(ask('PUT', key, b'\x00first')[0], 200)
                    self.assertEqual(ask('GET', key), (200, b'\x00first'))
                    self.assertEqual(client.ask('GET', key)[0], 403)
                    Path(folder, 'refuse').write_text('DELETE')
                    self.assertEqual(ask('DELETE', key)[0], 503)
                    self.assertEqual(ask('GET', key)[0], 200)
                    Path(folder, 'refuse').unlink()
                    self.assertEqual(ask('DELETE', key)[0], 204)
                    self.assertEqual(ask('GET', key)[0], 404)
                    self.assertEqual(ask('PUT', '/other-bucket/x', b'1')[0], 404)
                    self.assertEqual(ask('PUT', '/proof-documents/../host.key', b'1')[0], 404)
                    self.assertEqual(sorted(p.name for p in Path(folder).rglob('*') if p.is_file()), ['requests'])
            finally:
                outside.ROOT = kept


class LegacyCadvisorTest(unittest.TestCase):
    KEY = bytes(range(32))

    def test_the_cipher_is_the_standard_one(self):
        # NIST SP 800-38A, F.2.5, the first block. Its padding is a block of its own.
        key = bytes.fromhex('603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4')
        sealed = cadvisor.aes(key, bytes(range(16)), bytes.fromhex('6bc1bee22e409f96e93d7e117393172a'), True)
        self.assertEqual((len(sealed), sealed[:16].hex()), (32, 'f58c4c04d6e5f1ba779eabfb5f7bfbd6'))
        self.assertEqual(cadvisor.aes(key, bytes(range(16)), sealed, False).hex(), '6bc1bee22e409f96e93d7e117393172a')

    def test_a_record_loses_its_later_settings_and_nothing_else(self):
        spec = {'image': 'x', 'startup': {'command': ['--port=1', *cadvisor.FLAGS], 'healthcheck_command': ['wget'], 'host_network': True}}
        with tempfile.TemporaryDirectory() as folder:
            database, env = f'{folder}/hub.db', Path(folder, 'hub.env')
            env.write_text('ORBIT_DB=x\nAPP_KEY=base64:' + base64.b64encode(self.KEY).decode() + '\n')
            with sqlite3.connect(database) as db:
                db.execute('CREATE TABLE processes (id INTEGER, spec TEXT)')
                db.executemany('INSERT INTO processes VALUES (?, ?)', [(n, cadvisor.seal(self.KEY, json.dumps(spec).encode())) for n in (1, 2)])
            cadvisor.record(database, env, 1)
            with sqlite3.connect(database) as db:
                first, second = (json.loads(cadvisor.unseal(self.KEY, row[0])) for row in db.execute('SELECT spec FROM processes ORDER BY id'))
        self.assertEqual(first, {'image': 'x', 'startup': {'command': ['--port=1'], 'host_network': True}})
        self.assertEqual(second, spec)
        with self.assertRaises(SystemExit):
            cadvisor.unseal(bytes(32), cadvisor.seal(self.KEY, b'{}'))

    PROMETHEUS = ('scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: http://10.0.0.1:8080/api/v1/metrics/discovery\n'
                  '        refresh_interval: 30s\n    metric_relabel_configs:\n      - regex: x\n        action: keep\n')
    EARLIER = ('scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: http://10.0.0.1:8080/api/v1/metrics/discovery\n'
               '        refresh_interval: 30s\n')

    def test_prometheus_loses_its_rule_and_its_check(self):
        startup = {'command': ['--x'], 'files': {cadvisor.CONFIG: self.PROMETHEUS}, 'check_command': ['/bin/promtool']}
        self.assertEqual(cadvisor.earlier({'startup': startup}), {'startup': {'command': ['--x'], 'files': {cadvisor.CONFIG: self.EARLIER}}})

        def archive(name, text):
            out = io.BytesIO()
            with tarfile.open(fileobj=out, mode='w') as made:
                entry = tarfile.TarInfo(name)
                entry.size, entry.mode = len(text), 0o644
                made.addfile(entry, io.BytesIO(text.encode()))
            return out.getvalue()

        with tarfile.open(fileobj=io.BytesIO(cadvisor.config_archive(archive('prometheus.yml', self.PROMETHEUS)))) as made:
            self.assertEqual([(m.name, m.mode) for m in made], [('etc/prometheus/prometheus.yml', 0o644)])
            self.assertEqual(made.extractfile('etc/prometheus/prometheus.yml').read().decode(), self.EARLIER)

    def test_simulated_instances_have_the_groups_of_a_real_one(self):
        with tempfile.TemporaryDirectory() as folder:
            root, started = Path(folder), []

            def run(command, **_):
                started.append(command)
                return type('Worker', (), {'pid': 40 + len(started)})

            cadvisor.payloads(7, 2, ['system.slice/web.service', 'init.scope', 'system.slice', ''], root, run)
            for n, name in enumerate(('7', '8'), 41):
                top = root / ('lxc.payload.orbit-instances_instance-' + name)
                self.assertEqual(sorted(str(p.relative_to(top)) for p in top.rglob('*') if p.is_dir()), ['init.scope', 'system.slice', 'system.slice/web.service'])
                # A group with controllers for others holds no process itself.
                self.assertEqual(sorted(str(p.parent.relative_to(top)) for p in top.rglob('cgroup.subtree_control')), ['.', 'system.slice'])
                self.assertEqual((top / 'init.scope/cgroup.procs').read_text(), str(n))
            self.assertEqual(len(started), 2)

    def test_promtool_refuses_for_as_long_as_it_is_told_to(self):
        with tempfile.TemporaryDirectory() as folder:
            tool = Path(folder, 'layer/fs/bin/promtool')
            tool.parent.mkdir(parents=True)
            tool.write_text('real')
            layers = (folder + '/*/fs', folder + '/none/*')
            cadvisor.refuse(True, layers)
            self.assertIn('/bin/promtool.real check config', tool.read_text())
            self.assertEqual((tool.stat().st_mode & 0o777, tool.with_name('promtool.real').read_text()), (0o755, 'real'))
            cadvisor.refuse(False, layers)
            self.assertEqual((tool.read_text(), sorted(p.name for p in tool.parent.iterdir())), ('real', ['promtool']))
            with self.assertRaises(SystemExit):
                cadvisor.refuse(True, (folder + '/none/*',))


class PusherTest(unittest.TestCase):
    def test_an_event_is_signed_over_its_path_query_and_body(self):
        sent = []

        class Wire:
            def __enter__(self):
                return self

            __exit__ = settimeout = lambda self, *_args: None

            def sendall(self, data):
                sent.append(data.decode())

            def makefile(self, _mode):
                import io
                return io.BytesIO(b'HTTP/1.1 200 OK\r\n\r\n')

        kept, pusher.dial = pusher.dial, lambda _ask: Wire()
        try:
            ask = {'host': 'reverb.test', 'port': 443, 'app_id': 'app', 'key': 'public', 'secret': 'hidden',
                   'channel': 'private-proof', 'data': {'n': 1}}
            self.assertEqual(pusher.publish(ask, now=1700000000), 200)
        finally:
            pusher.dial = kept
        head, body = sent[0].split('\r\n\r\n')
        path, _, query = head.split(' ')[1].partition('?')
        unsigned, _, signature = query.partition('&auth_signature=')
        self.assertIn('auth_timestamp=1700000000', unsigned)
        self.assertIn('body_md5=' + hashlib.md5(body.encode()).hexdigest(), unsigned)
        self.assertEqual(signature, pusher.sign('hidden', f'POST\n{path}\n{unsigned}'))
        self.assertNotIn('hidden', sent[0])


if __name__ == '__main__':
    unittest.main()
