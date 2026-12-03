#!/usr/bin/env python3
"""Compare the fixture's authorized Reverb captures across the public cutover."""
import json
from pathlib import Path
import sys


def read_proof(path: str, owner: str) -> dict:
    proof = json.loads(Path(path).read_text())
    assert proof["owner"] == owner
    assert proof["status"] == "succeeded"
    assert proof["leftovers"] == 0
    assert proof["checks"] and all(proof["checks"].values())
    assert set(proof["reverb"]) == {
        "activity.created",
        "activity.updated",
        "operation.created",
        "operation.updated",
    }
    return proof


stock = read_proof(sys.argv[1], "php")
candidate = read_proof(sys.argv[2], "rust")
assert stock["scenario_id"] == candidate["scenario_id"]
assert stock.get("public_result", stock.get("result")) == candidate.get(
    "public_result", candidate.get("result")
)
assert stock["reverb"] == candidate["reverb"], "The public Reverb records differ"
print(json.dumps({
    "scenario_id": candidate["scenario_id"] + "-reverb",
    "php_vs_rust_parity": True,
    "php": stock,
    "rust": candidate,
}, indent=2))
