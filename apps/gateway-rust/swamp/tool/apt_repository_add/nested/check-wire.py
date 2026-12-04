"""Check the signed exchanges observed on the fixture bus and their durable receipts."""
import json
import re
import sys
from pathlib import Path

case, owner, identifier, wire = sys.argv[1:]
records = [json.loads(line) for line in Path(wire).read_text().splitlines() if line.startswith("{")]
reads = [entry for entry in records if entry["sid"] == 4]
orders = [entry for entry in records if entry["sid"] == 3]
receipts = [entry for entry in records if entry["sid"] == 2]
summary = {"signed_reads": len(reads), "signed_orders": len(orders), "durable_receipts": len(receipts)}
Path(wire).with_name("wire-counts.json").write_text(json.dumps(summary))
if owner == "php":
    assert not (reads or orders or receipts), "Stock operation used the fixture executor"
else:
    expected_reads, expected_orders = {
        "cluster.router_set": (7, 3),  # Three admission reads precede the seven Operation exchanges.
        "tool.apt_repository_add": (7, 4),
        "tool.apt_repository_remove": (7, 3),
        "tool.install": (7, 1),
        "tool.remove": (7, 1),
        "tool.remove-oversized": (3, 0),
        "tool.update": (7, 1),
        "tool.converge": (15, 2),
        "before-publication": (6, 7),
        "after-publication": (6, 6),
        "tool.release": (6, 6),  # Three admission reads precede the nine Operation exchanges.
    }[case]
    assert (len(reads), len(orders), len(receipts)) == (
        expected_reads, expected_orders, expected_orders
    ), "Signed exchange counts differed from the chart"
    if case in ("before-publication", "after-publication"):
        publication = next(entry for entry in receipts if entry["body"]["line"]["action"] == "symlink.publish_if_absent")
        recovery = next(entry for entry in reads if entry["body"]["operation"] == f"{identifier}:check-link-before-retirement")
        cleanup = [entry for entry in orders if entry["body"]["operation"].startswith(f"{identifier}:retire-")]
        assert cleanup and all(entry["at_ms"] >= publication["at_ms"] for entry in [recovery, *cleanup])
    assert all(entry["signature_verified"] for entry in reads + orders)
    for order, receipt in zip(orders, receipts, strict=True):
        expected = order["body"]
        returned = receipt["body"]
        line = returned["line"]
        assert order["subject"] == "orbit.node.1.orders" and receipt["subject"] == "orbit.receipts.1"
        assert order["at_ms"] <= receipt["at_ms"]
        assert expected["operation"].startswith(f"{identifier}:")
        assert expected["action"] == line["action"] and expected["operation"] == line["operation"]
        assert re.search(r"(?im)^Nats-Msg-Id:.*" + re.escape(expected["nonce"]), receipt["headers"])
print(json.dumps(summary))
