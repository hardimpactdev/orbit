"""Compare Reverb captures from repeated, signed firewall operations."""
from collections import Counter
from itertools import groupby
import json
from pathlib import Path
import sys


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def capture(path):
    ids = {int(value): index for index, value in enumerate((path / "ids").read_text().split(), 1)}
    requests = {value: index for index, value in enumerate((path / "requests").read_text().split(), 1)}
    responses = dict(line.split() for line in (path / "responses").read_text().splitlines())
    admissions = dict(zip(ids, list(responses)[::2], strict=True))
    rule = int((path / "rule").read_text())
    publishers = Counter()
    for line in (path.parents[1] / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        publishers[runtime, *json.loads(notice)] += 1
    records = []
    attributed = []
    for frame in lines(path / "frames.jsonl"):
        channel, event = frame["channel"], frame["event"]
        payload = json.loads(frame["data"])
        data = payload["data"]
        identifier = payload["id"]
        request = None
        if event.startswith("operation.") and identifier in ids:
            operation = ids[identifier]
            data["id"] = payload["id"] = operation
            if event == "operation.created":
                request = admissions[identifier]
            if channel.startswith("private-operation."):
                channel = f"private-operation.{operation}"
            if data["target_type"] == "firewall_rule":
                assert data["target_id"] == rule
                data["target_id"] = "rule"
        elif event.startswith("firewall.") and identifier == rule:
            data["id"] = payload["id"] = "rule"
        elif event.startswith("activity.") and data["request_id"] in requests:
            request = data["request_id"]
            data["id"] = payload["id"] = f"activity-{requests[request]}"
            data["request_id"] = requests[request]
            data["occurred_at"] = "timestamp"
            if data["duration_ms"] is not None:
                assert type(data["duration_ms"]) is int
                data["duration_ms"] = 0
        else:
            continue

        publisher = path.name, frame["channel"].removeprefix("private-"), event, identifier, data.get("sequence")
        assert publishers[publisher] > 0, (path, "missing publisher evidence", publisher)
        other = "php" if path.name == "rust" else "rust"
        assert not publishers[other, *publisher[1:]], (path, "two publishers", publisher)
        publishers[publisher] -= 1
        evidence = {"publisher": path.name, "channel": frame["channel"], "event": event,
                    "id": identifier, "sequence": data.get("sequence")}
        if request in responses:
            elapsed = frame["received_us"] - int(responses[request])
            assert elapsed >= 0, (path, "before HTTP completion", elapsed, frame)
            evidence["after_response_us"] = elapsed
        attributed.append(evidence)
        payload["at"] = "timestamp"
        records.append((channel, event, payload))

    orbit = [row for row in records if row[0] == "private-orbit"]
    for event in ("firewall.created", "firewall.deleted"):
        assert sum(row[1] == event for row in orbit) == 1, (path, event, orbit)
    for operation in ids.values():
        admission = [i for i, (_, event, payload) in enumerate(orbit)
                     if event == "operation.created" and payload["id"] == operation]
        activity = [i for i, (_, event, payload) in enumerate(orbit)
                    if event.startswith("activity.") and payload["data"]["request_id"] == operation * 2 - 1]
        assert len(admission) == 1 and len(activity) == 2, (path, admission, activity)
        assert activity[0] < admission[0] < activity[1], (path, "admission ordering", orbit)

    finals = []
    progress = []
    for final in lines(path / "final.jsonl"):
        operation = ids[final["id"]]
        final["id"] = operation
        if final["target_type"] == "firewall_rule":
            assert final["target_id"] == rule
            final["target_id"] = "rule"
        if "rule_id" in final["input"]:
            assert final["input"]["rule_id"] == rule
            final["input"]["rule_id"] = "rule"
        for step in final["steps"]:
            for field in ("started_at", "finished_at"):
                if step[field] is not None:
                    step[field] = "timestamp"
        for field in ("created_at", "started_at", "finished_at"):
            if final[field] is not None:
                final[field] = "timestamp"
        updates = [payload for channel, event, payload in records
                   if channel == f"private-operation.{operation}" and event == "operation.updated"]
        assert updates, (path, "no private progress", operation)
        last = updates[-1]["data"]
        for field in ("status", "current_step", "sequence"):
            assert last[field] == final[field], (path, field, last, final)
        finals.append(final)
        progress.append(updates)

    for row in attributed:
        print(json.dumps(row, separators=(",", ":")))
    return orbit, finals, progress



def project_capture(path):
    requests, operations, targets = {}, {}, {}
    for line in (path / "projects").read_text().splitlines():
        action, attempt, request, identifier, *target = line.split()
        requests[request] = (action, attempt)
        operations[int(identifier)] = action
        if target and target[0] != "-":
            targets[int(identifier)] = int(target[0])
    publishers = Counter()
    for line in (path.parents[2] / "publishers").read_text().splitlines():
        _, runtime, notice = line.split(" ", 2)
        publishers[runtime, *json.loads(notice)] += 1
    frames = []
    for frame in lines(path / "frames.jsonl"):
        event = frame["event"]
        payload = json.loads(frame["data"])
        identifier = payload["id"]
        data = payload["data"]
        if event == "operation.created" and identifier in operations:
            action, attempt = operations[identifier], "no"
            data["id"] = payload["id"] = action
            if identifier in targets:
                assert data["target_id"] == targets[identifier] and data["target_type"] == "conn_pairing"
                data["target_id"] = "pairing"
        elif event.startswith("activity.") and data["request_id"] in requests:
            action, attempt = requests[data["request_id"]]
            data["request_id"] = f"{action}-{attempt}"
            data["id"] = payload["id"] = f"activity-{action}-{attempt}"
            data["occurred_at"] = "timestamp"
            if data["duration_ms"] is not None:
                assert type(data["duration_ms"]) is int
                data["duration_ms"] = 0
        else:
            continue
        assert frame["channel"] == "private-orbit", frame
        publisher = frame["channel"].removeprefix("private-"), event, identifier, data.get("sequence")
        assert publishers[path.name, *publisher] == 1, (path, publisher)
        other = "php" if path.name == "rust" else "rust"
        assert not publishers[other, *publisher], (path, "two publishers", publisher)
        payload["at"] = "timestamp"
        frames.append((action, attempt, event, payload))

    for action in project_actions:
        for attempt in ("no", "yes"):
            names = [event for name, replay, event, _ in frames if (name, replay) == (action, attempt)]
            expected = ["activity.created", "activity.updated"]
            if attempt == "no":
                expected.insert(1, "operation.created")
            assert names == expected, (path, action, attempt, names)
    return frames


def transitions(updates):
    return [transition for transition, _ in groupby(
        (row["data"]["status"], row["data"]["current_step"]) for row in updates
    )]


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


base = Path(sys.argv[1])
if len(sys.argv) == 2:
    samples = [(capture(path / "php"), capture(path / "rust")) for path in sorted(base.glob("[0-9]*"))]
    assert len(samples) >= 3, "The comparison requires at least three paired captures"
    for stock, routed in samples:
        assert canonical(stock[0]) == canonical(routed[0]), ("Orbit frames differ", stock[0], routed[0])
        assert canonical(stock[1]) == canonical(routed[1]), ("Final Operation state differs", stock[1], routed[1])
        for index, actual in enumerate(routed[2]):
            php_samples = [php[2][index] for php, _ in samples]
            assert transitions(actual) in [transitions(expected) for expected in php_samples], (
                "Visible progress differs", [transitions(expected) for expected in php_samples], transitions(actual)
            )
            permitted = {canonical(row) for sample in php_samples for row in sample}
            sequences = [row["data"]["sequence"] for row in actual]
            assert all(type(sequence) is int for sequence in sequences)
            assert sequences == sorted(set(sequences)), ("Rust repeated or reordered a progress frame", actual)
            for row in actual:
                assert canonical(row) in permitted, ("Unexpected Rust progress frame", row)
merge_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-project-merge"
cleanup_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-conn-cleanup"
pairing_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-conn-pairing-create"
revocation_only = len(sys.argv) > 2 and sys.argv[2] == "broadcast-conn-pairing-revoke"
project_actions = ("inspect", "routine")
if cleanup_only:
    project_actions = ("cleanup",)
elif pairing_only:
    project_actions = ("pairing-create",)
elif revocation_only:
    project_actions = ("pairing-revoke",)
elif merge_only:
    project_actions = ("merge",)
project_samples = sorted((base / "project").glob("[0-9]*"))
assert len(project_samples) >= 3, "The comparison requires at least three Project captures"
for path in project_samples:
    php_project = project_capture(path / "php")
    rust_project = project_capture(path / "rust")
    assert canonical(php_project) == canonical(rust_project), ("Project frames differ", php_project, rust_project)
if cleanup_only:
    print("conn-cleanup-broadcast-parity=matched")
elif pairing_only:
    print("conn-pairing-create-broadcast-parity=matched")
elif revocation_only:
    print("conn-pairing-revoke-broadcast-parity=matched")
else:
    print("project-merge-broadcast-parity=matched" if merge_only else "project-admission-broadcast-parity=matched")
if len(sys.argv) == 2:
    print("broadcast-parity=matched replay=matched unauthorized=denied")
