"""The stand-in Bitwarden CLI and its server. The CLI has to notice whatever the Gateway could do wrong around it."""
import contextlib
import json
import os
import tempfile
import unittest
import uuid

from fixtures import load

vault = load('vault')
COLLECTION, ORGANIZATION = str(uuid.UUID(int=2)), str(uuid.UUID(int=3))
SETTINGS = {'account': 'vault@example.test', 'client_id': 'user.proof', 'client_secret': 'client-secret',
            'master_password': 'master-password', 'organization': ORGANIZATION, 'collections': [COLLECTION]}


def item(password='pw', source='database-connection:1'):
    return {'type': 2, 'name': 'shop', 'notes': 'n', 'organizationId': ORGANIZATION, 'collectionIds': [COLLECTION],
            'fields': [{'type': 1, 'name': 'password', 'value': password}, {'type': 0, 'name': 'orbit.source', 'value': source}]}


@contextlib.contextmanager
def home(mode=0o700, base='/dev/shm'):
    with tempfile.TemporaryDirectory(dir=base) as folder:
        os.chmod(folder, mode)
        before = os.getcwd()
        os.chdir(folder)
        try:
            yield folder, {name: folder for name in vault.HOME_VARIABLES} | {'NODE_EXTRA_CA_CERTS': '/etc/ssl/certs/ca.crt'}
        finally:
            os.chdir(before)


class CliTest(unittest.TestCase):
    def refused(self, code, argv, environment, body=''):
        with self.assertRaises(SystemExit) as stopped:
            vault.cli(argv, environment, lambda: body)
        self.assertEqual(stopped.exception.code, code, argv)

    CONFIG = ['--nointeraction', '--raw', 'config', 'server', 'https://10.241.20.11:8447/']

    def test_it_keeps_its_server_in_a_private_folder_in_memory_only(self):
        with home() as (folder, environment):
            self.assertEqual(vault.cli(self.CONFIG, environment, str), '')
            with open(os.path.join(folder, 'data.json'), encoding='utf-8') as kept:
                self.assertEqual(json.load(kept), {'server': 'https://10.241.20.11:8447/'})
        with home(mode=0o755) as (_, environment):
            self.refused(91, self.CONFIG, environment)
        disk = os.path.dirname(os.path.abspath(__file__))
        if not vault.in_memory(disk):
            with home(base=disk) as (_, environment):
                self.refused(91, self.CONFIG, environment)

    def test_it_refuses_a_secret_where_none_belongs(self):
        with home() as (_, environment):
            vault.cli(self.CONFIG, environment, str)
            login = ['--nointeraction', '--raw', 'login', '--apikey']
            self.refused(94, login, environment)
            self.refused(94, login, {**environment, 'BW_CLIENTID': 'a', 'BW_CLIENTSECRET': 'b', 'APP_KEY': 'c'})
            self.refused(94, self.CONFIG, {**environment, 'BW_SESSION': 'x'})
            self.refused(94, login, {**environment, 'HOME': '/root', 'BW_CLIENTID': 'a', 'BW_CLIENTSECRET': 'b'})
            self.refused(95, login, {**environment, 'BW_CLIENTID': 'a', 'BW_CLIENTSECRET': 'b'}, 'client-secret')
            self.refused(95, ['--nointeraction', '--raw', 'create', 'item'], {**environment, 'BW_SESSION': 'x'})

    def test_it_takes_only_the_arguments_the_real_one_takes(self):
        with home() as (_, environment):
            self.refused(92, ['--raw', 'sync', '--force'], environment)
            for args in (['login', '--apikey', 'secret'], ['unlock', 'master-password'], ['config', 'server', 'http://plain'],
                         ['delete', 'item', COLLECTION], ['list', 'items', '--collectionid', 'x'], ['export']):
                self.refused(93, ['--nointeraction', '--raw', *args], environment)


class ServerTest(unittest.TestCase):
    def setUp(self):
        self.settings = dict(SETTINGS)
        self.vault = vault.Vault(lambda: self.settings)

    def ask(self, command, *args, body=None, **more):
        return self.vault.answer({'command': command, 'args': list(args), 'body': body, 'token': None, 'session': None, **more})

    def session(self):
        token = self.ask('login', client_id='user.proof', client_secret='client-secret')['token']
        return {'token': token, 'session': self.ask('unlock', token=token, master_password='master-password')}

    def test_each_step_needs_the_one_before_it(self):
        for wrong in ({'client_id': 'user.proof', 'client_secret': 'x'}, {'client_id': 'x', 'client_secret': 'client-secret'}):
            with self.assertRaises(vault.Denied):
                self.ask('login', **wrong)
        token = self.ask('login', client_id='user.proof', client_secret='client-secret')['token']
        with self.assertRaises(vault.Denied):
            self.ask('sync', token=token)
        with self.assertRaises(vault.Denied):
            self.ask('unlock', token=token, master_password='x')
        held = self.session()
        self.assertEqual(self.ask('status', **held)['userEmail'], 'vault@example.test')
        self.ask('logout', token=held['token'])
        with self.assertRaises(vault.Denied):
            self.ask('status', **held)

    def test_items_live_in_their_collection_until_they_are_deleted_and_show_no_secret(self):
        held = self.session()
        made = self.ask('create', 'item', body=item(), **held)
        listed = ['items', '--collectionid', COLLECTION]
        self.assertEqual([each['id'] for each in self.ask('list', *listed, **held)], [made['id']])
        changed = {key: value for key, value in item('pw2').items() if key != 'collectionIds'}
        self.assertEqual(self.ask('edit', 'item', made['id'], body=changed, **held)['collectionIds'], [COLLECTION])
        state = self.vault.state()
        self.assertEqual(state['items'][0]['fields']['orbit.source'], 'database-connection:1')
        self.assertNotIn('pw2', json.dumps(state))
        thrown = self.vault.seed({**item(source='database-connection:9'), 'trash': True})
        self.assertEqual([each['id'] for each in self.ask('list', *listed, '--trash', **held)], [thrown])
        self.assertEqual(len(self.ask('list', *listed, **held)), 1)
        for key in (made['id'], thrown):
            self.ask('delete', 'item', key, '--permanent', **held)
        with self.assertRaises(vault.Denied):
            self.ask('delete', 'item', thrown, '--permanent', **held)
        self.assertEqual(self.vault.state()['items'], [])

    def test_a_refused_command_and_a_lost_collection_change_nothing(self):
        held = self.session()
        self.settings['refuse'] = ['create']
        with self.assertRaises(vault.Denied):
            self.ask('create', 'item', body=item(), **held)
        self.settings.update(refuse=[], collections=[])
        with self.assertRaises(vault.Denied):
            self.ask('create', 'item', body=item(), **held)
        self.assertEqual((self.ask('list', 'collections', **held), self.vault.state()['items']), ([], []))


if __name__ == '__main__':
    unittest.main()
