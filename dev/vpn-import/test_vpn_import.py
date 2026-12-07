"""Tests of vpn-import.py against the fixture. Run: python3 -m unittest discover -s dev/vpn-import"""

import importlib.util
import json
import os
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("vpn_import", os.path.join(HERE, "vpn-import.py"))
vpn_import = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vpn_import)

GATEWAY_FIXTURE = os.path.join(HERE, "..", "..", "crates", "gateway", "tests", "fixtures", "vpn-import", "body.json")


class FixtureTest(unittest.TestCase):
    def setUp(self):
        self.body = vpn_import.read_fixture(os.path.join(HERE, "fixture"))

    def test_the_body_is_the_one_the_gateway_tests_map(self):
        with open(GATEWAY_FIXTURE, encoding="utf-8") as f:
            self.assertEqual(self.body, json.load(f))

    def test_no_private_key_leaves_a_node(self):
        text = json.dumps(self.body)
        self.assertNotIn("PrivateKey", text)
        self.assertNotIn("FIXTUREPRIVATEKEY", text)
        self.assertNotIn("private-key", text)

    def test_hub_and_peer_lines(self):
        self.assertEqual(self.body["hub"], {"address": "10.44.0.1/24", "listen_port": 51820, "endpoint": "vpn.example.net:51820"})
        self.assertEqual(self.body["domains"], ["orbit", "test"])

    def test_a_missing_line_stops_the_import(self):
        with self.assertRaises(SystemExit):
            vpn_import.conf_values("[Interface]\nAddress = 10.44.0.1/24\n", ["Address", "ListenPort"])


if __name__ == "__main__":
    unittest.main()
