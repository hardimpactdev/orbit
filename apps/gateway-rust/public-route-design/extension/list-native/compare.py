#!/usr/bin/env python3
"""Compare the two ordinary public GETs from their recorded observations."""

import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
expected = [("tasks", False), ("ai-router", False), ("documents", True), ("vault", False), ("conn", False)]


def lines(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines()]


before = json.loads((root / "before.json").read_text())
after = json.loads((root / "after.json").read_text())
assert before == after, "Fixture file identity, settings or durable state changed."
assert before["operations"] == before["jobs"] == 0
assert len(before["settings"]) == 4, "Expected exactly four seeded switch rows."
result = {"store": {key: before[key] for key in ("device", "inode")}, "legs": {}, "settings_unchanged": True, "operations": 0, "queued_jobs": 0}
for owner in ("stock", "rust"):
    path = root / owner
    request_id = (path / "request-id").read_text().strip()
    http = (path / "response.http").read_text().replace("\r\n", "\n")
    header, body = http.split("\n\n", 1)
    assert header.splitlines()[0].split()[1] == "200"
    request_headers = [line.split(":", 1)[1].strip() for line in header.splitlines()[1:] if line.lower().startswith("x-orbit-request-id:")]
    assert request_headers == [request_id]
    reply = json.loads(body)
    assert list(reply) == ["data", "meta"] and reply["meta"] == {"request_id": request_id}
    assert list(reply["data"].items()) == expected and all(type(value) is bool for value in reply["data"].values())
    front = (path / "front.sha256").read_text().strip()
    assert lines(path / "ingress.jsonl") == [
        {"method": "GET", "path": "/api/v1/extensions", "remote_addr": "10.45.0.2", "front": front}
    ], "Expected one ordinary WireGuard GET through the pinned front controller."
    opened = lines(path / "opened-php.jsonl")
    assert opened and all(entry == {**result["store"], "front": front} for entry in opened)
    assert lines(path / "dispatch-services.jsonl") == [], "A product dispatch service was used."
    outbound = lines(path / "outbound.jsonl")
    php_selects = lines(path / "php-settings.jsonl")
    rust_selects = private = 0
    if owner == "stock":
        assert outbound == [] and php_selects == [{"select": True}] * 5
    else:
        assert outbound == [{"method": "GET", "path": "/api/v1/extensions"}] and php_selects == []
        reader = (path / "rust.log").read_text().splitlines()
        assert [line for line in reader if line.startswith("extension-reader-ready ")] == [
            f"extension-reader-ready {before['device']} {before['inode']}"
        ]
        assert [line for line in reader if line.startswith("extension-settings-select ")] == [
            f"extension-settings-select {request_id} 1"
        ]
        assert [line for line in reader if line.startswith("extension-private-response ")] == [
            f"extension-private-response {request_id} 200"
        ]
        rust_selects = private = 1
    result["legs"][owner] = {
        "request_id": request_id,
        "duration_seconds": float((path / "duration").read_text()),
        "php_settings_selects": len(php_selects),
        "rust_settings_selects": rust_selects,
        "private_exchanges": private,
        "opened_store_matched": True,
        "signed_orders": 0,
        "engine_deliveries": 0,
        "runtime_swamp_calls": 0,
    }
print(json.dumps(result, indent=2))
