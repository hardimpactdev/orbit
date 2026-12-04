"""Compare the public Reverb contract with the native Operation history."""
from collections import Counter
import json
from pathlib import Path
import sqlite3
import sys

capture = Path(sys.argv[1])
db = sqlite3.connect("file:/home/orbit/.orbit/gateway.sqlite?mode=ro", uri=True)
rust_sends = Counter(tuple(json.loads(line)) for line in (capture / "rust-publishers").read_text().splitlines())


def read(leg):
    directory = capture / leg
    operations = [int(value) for value in (directory / "operations").read_text().split()]
    frames = [json.loads(line) for line in (directory / "frames.jsonl").read_text().splitlines()]
    result = []
    for operation in operations:
        request, sequence, status, state = db.execute(
            "select request_id,sequence,status,state from operations where id=?", (operation,)
        ).fetchone()
        steps = json.loads(state)["native_progress"]["steps"].values()
        history = {(row["name"], row["status"]) for row in steps}
        selected, updates, orbit_updates = [], [], []
        for frame in frames:
            channel, event = frame["channel"], frame["event"]
            payload = json.loads(frame["data"])
            data = payload["data"]
            if event.startswith("operation.") and payload["id"] == operation:
                assert set(data) == {"id", "kind", "target_type", "target_id", "status", "sequence", "current_step"}
                assert type(data["sequence"]) is int and data["sequence"] <= sequence
                normalized_id = "operation"
                if data["current_step"] is not None:
                    assert any(name == data["current_step"] for name, _ in history), (leg, operation, data)
                if event == "operation.updated":
                    if channel == f"private-operation.{operation}":
                        updates.append(data)
                    else:
                        assert channel == "private-orbit", channel
                        orbit_updates.append(data)
                        selected.append((event, None))
            elif event.startswith("activity.") and data["request_id"] == request:
                assert channel == "private-orbit", channel
                normalized_id = "activity"
                data["request_id"] = "request"
                data["occurred_at"] = "time"
                if data["duration_ms"] is not None:
                    assert type(data["duration_ms"]) is int
                    data["duration_ms"] = 0
            else:
                continue

            if leg == "rust":
                key = (channel.removeprefix("private-"), event, payload["id"], data.get("sequence"))
                assert rust_sends[key] > 0, (leg, operation, "Missing Rust publisher evidence", key)
                rust_sends[key] -= 1
            if event != "operation.updated":
                data["id"] = payload["id"] = normalized_id
                if event == "operation.created":
                    assert channel == "private-orbit"
                    data["target_id"] = "connection"
                payload["at"] = "time"
                selected.append((event, payload))

        names = [event for event, _ in selected]
        assert names.count("operation.created") == 1, (leg, operation, names)
        assert names.count("activity.created") == names.count("activity.updated") == 1, (leg, operation, names)
        assert names[:3] == ["activity.created", "operation.created", "activity.updated"], (leg, operation, names)
        for channel in (updates, orbit_updates):
            observed = [(row["status"], row["current_step"], row["sequence"]) for row in channel]
            assert observed and observed[-1] == (status, None, sequence), (leg, operation, status, sequence, observed)
            assert all(row[0] in {"running", status} for row in observed), (leg, operation, observed)
            assert [row[2] for row in observed] == sorted(row[2] for row in observed), (leg, operation, observed)
        summary = [(event, payload) for event, payload in selected if payload is not None]
        result.append((summary, history, status))
    return result


php, rust = read("php"), read("rust")
assert len(php) == len(rust) == 6
for index, (expected, observed) in enumerate(zip(php, rust, strict=True)):
    assert expected == observed, (index, expected, observed)
print("database-reverb=matched")
