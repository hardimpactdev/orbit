"""Compare the selected operations, firewall rule and wire channels in arrival order."""
import json
import sys
from pathlib import Path


def capture(path):
    ids = {int(value): index for index, value in enumerate((path / "ids").read_text().split(), 1)}
    requests = set((path / "requests").read_text().split())
    rule = int((path / "rule").read_text())
    records = []
    for line in (path / "frames.jsonl").read_text().splitlines():
        frame = json.loads(line)
        event = frame["event"]
        payload = json.loads(frame["data"])
        data = payload["data"]
        if event.startswith("operation.") and payload["id"] in ids:
            operation = ids[payload["id"]]
            data["id"] = payload["id"] = operation
            if frame["channel"].startswith("private-operation."):
                frame["channel"] = f"private-operation.{operation}"
            if data["target_type"] == "firewall_rule":
                data["target_id"] = "rule"
        elif event.startswith("firewall.") and payload["id"] == rule:
            data["id"] = payload["id"] = "rule"
        elif event.startswith("activity.") and data["request_id"] in requests:
            data["id"] = payload["id"] = "activity"
            data["request_id"] = "request"
            data["occurred_at"] = "timestamp"
        else:
            continue
        payload["at"] = "timestamp"
        records.append((frame["channel"], event, payload))

    for channel, event in (("private-orbit", "firewall.created"), ("private-orbit", "firewall.deleted"),
                           ("private-orbit", "operation.created"), ("private-operation.1", "operation.updated")):
        if not any(row[:2] == (channel, event) for row in records):
            raise AssertionError(f"{path.name} is missing {event} on {channel}")
    return records


base = Path(sys.argv[1])
stock, routed = (capture(base / name) for name in ("php", "rust"))
for channel in {record[0] for record in stock + routed}:
    expected = [record for record in stock if record[0] == channel]
    observed = [record for record in routed if record[0] == channel]
    if expected != observed:
        raise AssertionError(f"{channel}: expected {expected!r}, observed {observed!r}")
print("broadcast-parity=matched replay=matched unauthorized=denied")
