"""Regression tests for the firewall broadcast wire contract."""
from copy import deepcopy
from pathlib import Path
import unittest

from compare import compare_progress, normalize_record, response_delta_us


class BroadcastContractTest(unittest.TestCase):
    def setUp(self):
        self.payload = {
            "type": "firewall.created", "id": 27, "at": "2026-12-03T22:29:24+00:00",
            "data": {"id": 27, "action": "deny"},
        }

    def test_normalize_valid_record(self):
        normalize_record(self.payload, "deny")
        self.assertEqual(self.payload["id"], "deny")
        self.assertEqual(self.payload["data"]["id"], "deny")
        self.assertEqual(self.payload["at"], "timestamp")

    def test_activity_arrives_before_http_client_finishes_reading(self):
        frame = {"event": "activity.created", "received_us": 9_615}
        self.assertEqual(response_delta_us(Path("1/php"), frame, 10_000), -385)
        with self.assertRaisesRegex(AssertionError, "before HTTP completion"):
            response_delta_us(Path("1/rust"), frame, 10_000)
        self.assertEqual(response_delta_us(Path("1/rust"), frame, 9_615), 0)

    def test_wrong_or_missing_rule_id(self):
        for nested in ({"id": 28}, {"id": "27"}, {}):
            with self.subTest(nested=nested):
                self.payload["data"] = {"action": "deny", **nested}
                with self.assertRaisesRegex(AssertionError, "record ID mismatch"):
                    normalize_record(self.payload, "deny")

    def test_missing_or_malformed_at(self):
        for at in (None, "", "2026-12-03", "2026-12-03T22:29:24", "2026-12-03T22:29:24+00:99",
                   "2026-02-30T22:29:24+00:00"):
            with self.subTest(at=at):
                payload = deepcopy(self.payload)
                if at is None:
                    del payload["at"]
                else:
                    payload["at"] = at
                with self.assertRaises((AssertionError, ValueError)):
                    normalize_record(payload, "deny")

    def test_dropped_private_update_with_the_same_status_and_step(self):
        expected = [{"data": {"status": "running", "current_step": "apply", "sequence": sequence}}
                    for sequence in (2, 3, 4)]
        compare_progress(expected, deepcopy(expected))
        with self.assertRaisesRegex(AssertionError, "private Operation frames differ"):
            compare_progress(expected, [expected[0], expected[2]])


if __name__ == "__main__":
    unittest.main()
