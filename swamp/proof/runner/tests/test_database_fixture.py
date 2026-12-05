"""The managed database fixture of the base preparation (fleet.py `database_fixture`): servers made only when missing, through the API."""
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fleet as fleet_module  # noqa: E402

NODES = {'gateway': {'instance': 'nested-gateway', 'node_id': 1}, 'app-dev': {'instance': 'nested-app-dev', 'node_id': 3},
         'app-prod': {'instance': 'nested-app-prod', 'node_id': 4}}


class FakeApi(fleet_module.Fleet):
    def __init__(self, rows, made_status='succeeded'):
        super().__init__(NODES)
        self.rows = rows
        self.made_status = made_status
        self.requests = []

    def api(self, request, timeout=240):
        self.requests.append(request)
        if request['method'] == 'GET':
            return {'status': 200, 'body': {'data': self.rows}}
        return {'status': 202, 'body': {'data': {'id': 7}}, 'operation': {'status': self.made_status, 'error_code': None}}


def server(slug, driver, status='active', node_id=3):
    return {'slug': slug, 'driver': driver, 'node_id': node_id, 'status': status}


class DatabaseFixtureTest(unittest.TestCase):
    def test_only_missing_servers_are_made_through_the_api_and_followed(self):
        fleet = FakeApi([server('proof-pgsql', 'pgsql')])
        fleet_module.database_servers(fleet)
        posts = [request for request in fleet.requests if request['method'] == 'POST']
        self.assertEqual([post['body'] for post in posts], [{'slug': 'proof-mysql', 'node_id': 3, 'driver': 'mysql'}])
        self.assertEqual((posts[0]['path'], posts[0]['follow']), ('/api/v1/database-servers', 'data.id'))

    def test_a_held_server_of_another_shape_or_a_failed_create_stops_the_setup(self):
        for rows, status in (([server('proof-pgsql', 'mysql'), server('proof-mysql', 'mysql')], 'succeeded'),
                             ([server('proof-pgsql', 'pgsql', status='failed')], 'succeeded'),
                             ([server('proof-pgsql', 'pgsql')], 'failed')):
            with self.subTest(rows=rows, status=status), self.assertRaises(fleet_module.FleetError):
                fleet_module.database_servers(FakeApi(rows, status))

    def test_the_base_is_ready_only_with_both_servers_active_on_app_dev(self):
        both = [server('proof-pgsql', 'pgsql'), server('proof-mysql', 'mysql')]
        self.assertTrue(fleet_module.database_fixture_ready(FakeApi(both)))
        for rows in (both[:1], [both[0], server('proof-mysql', 'mysql', node_id=4)], [both[0], server('proof-mysql', 'mysql', 'provisioning')]):
            with self.subTest(rows=rows):
                self.assertFalse(fleet_module.database_fixture_ready(FakeApi(rows)))

    def test_the_rust_gateway_restarts_only_when_the_env_changed(self):
        fleet = FakeApi([server('proof-pgsql', 'pgsql'), server('proof-mysql', 'mysql')])
        for changed, restarts in ((True, 2), (False, 0)):
            with self.subTest(changed=changed), \
                    patch.object(fleet_module, 'database_recipient', return_value='k' * 44), \
                    patch.object(fleet_module, 'database_environment', return_value=changed) as environment, \
                    patch.object(fleet_module.Fleet, 'must') as must:
                fleet_module.database_fixture(fleet)
                environment.assert_called_once_with(3, 'k' * 44)
                self.assertEqual(must.call_count, restarts)


if __name__ == '__main__':
    unittest.main()
