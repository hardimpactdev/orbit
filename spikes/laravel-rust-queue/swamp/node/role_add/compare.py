"""Compare fresh PHP and Rust fixtures, keeping timings from both legs."""

import json
import sys
from pathlib import Path


php, rust = (json.loads(Path(path).read_text()) for path in sys.argv[1:])
assert php["effects_verified"] and rust["effects_verified"]
assert len(php["effects"]) == len(rust["effects"])
effects = []
for expected, observed in zip(php["effects"], rust["effects"], strict=True):
    comparison = {key: value for key, value in expected.items() if key != "elapsed_ms"}
    actual = {key: value for key, value in observed.items() if key != "elapsed_ms"}
    assert comparison == actual, "PHP/Rust parity differs in: " + ", ".join(sorted(
        key for key in comparison.keys() | actual.keys() if comparison.get(key) != actual.get(key)
    ))
    del actual["fingerprint"]
    if "node_updated" in actual:
        payload = actual.pop("node_updated")
        actual["node_updated"] = {
            "channel": "private-orbit", "payload_matches": True, "count": 1,
            "roles": payload["roles"], "assignments": payload["assignments"],
            "primary_agent": payload["primary_agent"],
        }
    effects.append({**actual, "fingerprint_matches": True, "php_elapsed_ms": expected["elapsed_ms"],
                    "rust_elapsed_ms": observed["elapsed_ms"]})
print(json.dumps({"effects_verified": True, "parity": True, "effects": effects}, separators=(",", ":")))
