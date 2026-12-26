"""The stand-in vendor feeds follow what this checkout approves."""

import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import steps  # noqa: E402
from step_ops import provider_feeds as feeds  # noqa: E402


class ProviderFeedsTest(unittest.TestCase):
    def test_each_vendor_offers_the_approved_version_unless_newer_names_it(self):
        pins = feeds.approved()
        self.assertEqual(set(pins), set(feeds.VENDORS))
        quiet, updates = feeds.routes([]), feeds.routes(list(feeds.VENDORS))
        for name, (version, files) in pins.items():
            for url, _ in files:
                self.assertIn(version, url, name)
            later = feeds.later(version)
            for path in feeds.feed(name, pins[name], False):
                if path.endswith(('latest', '.json')):
                    self.assertIn(version, json.dumps(quiet[f'GET {path}']))
                    self.assertIn(later, json.dumps(updates[f'GET {path}']))

    def test_a_vendor_the_hub_does_not_read_is_refused(self):
        with self.assertRaises(steps.Infra):
            feeds.routes(['gemini'])


if __name__ == '__main__':
    unittest.main()
