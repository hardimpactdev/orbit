"""Regression tests for the firewall broadcast wire contract."""
from contextlib import redirect_stdout
from copy import deepcopy
from io import StringIO
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from compare import capture, compare_progress, normalize_record, response_delta_us


def firewall_capture(path, *, deny_update_id=None, deny_update_timestamp=None):
    """Write one publisher's four operations, including admissions and replays."""
    path.mkdir(parents=True)
    frames, publishers, finals, requests = [], [], [], []
    timestamp = "2026-12-03T22:29:24+00:00" if path.name == "rust" else "2026-12-03T23:29:24+01:00"
    offset = 0 if path.name == "rust" else 1000

    def emit(event, identifier, data, channel="private-orbit"):
        payload = {"type": event, "id": identifier, "at": timestamp, "data": {"id": identifier, **data}}
        frames.append(json.dumps({"channel": channel, "event": event, "data": json.dumps(payload), "received_us": 2}))
        notice = [channel.removeprefix("private-"), event, identifier, data.get("sequence")]
        publishers.append(f"record-broadcast {path.name} {json.dumps(notice)}")

    for operation, (verb, action) in enumerate((
        ("allow", "allow"), ("remove", "allow"), ("deny", "deny"), ("remove", "deny"),
    ), offset + 1):
        rule = offset + (41 if action == "allow" else 42)
        target = {"target_type": "firewall_rule", "target_id": rule}
        progress = {**target, "status": "succeeded", "current_step": "done", "sequence": 1}
        finals.append(json.dumps({
            "id": operation, "kind": f"firewall.{verb}", "input": {"action": action, "rule_id": rule},
            **progress, "steps": [], "created_at": timestamp, "started_at": timestamp, "finished_at": timestamp,
        }))
        for replay in (False, True):
            request = f"{path.name}-{len(requests) + 1}"
            row = offset + 101 + len(requests)
            requests.append(request)
            activity = {"request_id": request, "duration_ms": None, "occurred_at": timestamp}
            emit("activity.created", row, activity)
            if not replay:
                emit("operation.created", operation, target)
            if verb == "deny" and not replay:
                if deny_update_id is not None:
                    row = deny_update_id
                if deny_update_timestamp is not None:
                    del activity["occurred_at"]
                    activity.update(deny_update_timestamp)
            emit("activity.updated", row, activity)
        emit("firewall.deleted" if verb == "remove" else "firewall.created", rule, {"action": action})
        emit("operation.updated", operation, progress)
        emit("operation.updated", operation, progress, f"private-operation.{operation}")

    for name, rows in (("ids", map(str, range(offset + 1, offset + 5))), ("requests", requests),
                       ("responses", [f"{request} 1" for request in requests]),
                       ("final.jsonl", finals), ("frames.jsonl", frames)):
        (path / name).write_text("\n".join(rows) + "\n")
    with (path.parents[1] / "publishers").open("a") as log:
        log.write("\n".join(publishers) + "\n")
    with redirect_stdout(StringIO()):
        return capture(path)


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

    def test_activity_update_must_match_created_row(self):
        with TemporaryDirectory() as root:
            pair = Path(root)
            self.assertEqual(firewall_capture(pair / "1/php"), firewall_capture(pair / "1/rust"))
        for publisher in ("php", "rust"):
            with self.subTest(publisher=publisher), TemporaryDirectory() as root:
                with self.assertRaisesRegex(AssertionError, "Activity ID mismatch"):
                    firewall_capture(Path(root) / "1" / publisher, deny_update_id=605)

    def test_activity_occurred_at_must_be_present_and_well_formed(self):
        for fields in ({}, {"occurred_at": None}, {"occurred_at": "bad"},
                       {"occurred_at": "2026-02-30T00:00:00+00:00"}):
            with self.subTest(fields=fields), TemporaryDirectory() as root:
                with self.assertRaises((AssertionError, ValueError)):
                    firewall_capture(Path(root) / "1/rust", deny_update_timestamp=fields)

    def test_empty_activity_occurred_at_differs_from_populated(self):
        with TemporaryDirectory() as root:
            pair = Path(root) / "1"
            stock = firewall_capture(pair / "php")
            routed = firewall_capture(pair / "rust", deny_update_timestamp={"occurred_at": ""})
            self.assertNotEqual(stock, routed)


if __name__ == "__main__":
    unittest.main()
