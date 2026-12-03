"""Match authenticated Target Set receipts to the pinned signed order frames and durable journal."""
import base64
import collections
import json
import subprocess
import sys
import tempfile
from pathlib import Path

directory = Path(sys.argv[1])
accepted = json.loads((directory / "accepted.json").read_text())
operation = accepted["data"]["id"]
prefix = f"{operation}:"
public_key = base64.b64decode((directory / "gateway-order-public-key").read_text().strip(), validate=True)
assert len(public_key) == 32
frames = [
    json.loads(line) for line in (directory / "tap.log").read_text().splitlines()
    if line.startswith("{")
]
orders = []
receipts = []
engine = []
for frame in frames:
    body = frame["body"]
    payload = (body or {}).get("payload", {})
    receipt = (body or {}).get("line", {})
    subject = frame["subject"]
    if str(payload.get("operation", "")).startswith(prefix):
        assert subject == f"orbit.node.{payload['node']}.orders"
        assert frame["msg_id"] == payload["nonce"]
        message, signature = frame["signed_order"].split(".", 1)
        message = base64.b64decode(message, validate=True)
        signature = base64.b64decode(signature, validate=True)
        assert json.loads(message) == payload
        with tempfile.TemporaryDirectory() as work:
            path = Path(work)
            (path / "key").write_bytes(bytes.fromhex("302a300506032b6570032100") + public_key)
            (path / "message").write_bytes(message)
            (path / "signature").write_bytes(signature)
            subprocess.run(
                ["openssl", "pkeyutl", "-verify", "-pubin", "-rawin", "-keyform", "DER",
                 "-inkey", str(path / "key"), "-in", str(path / "message"),
                 "-sigfile", str(path / "signature")],
                check=True, stdout=subprocess.DEVNULL,
            )
        orders.append(frame)
    if str(receipt.get("operation", "")).startswith(prefix):
        assert subject == f"orbit.receipts.{body['node']}"
        receipts.append(frame)
    if subject.startswith("orbit.engine.") and (body or {}).get("operation") == operation:
        engine.append(frame)

orders_by_id = {frame["msg_id"]: frame for frame in orders}
assert orders and len(orders_by_id) == len(orders)
matched = set()
for frame in receipts:
    order = orders_by_id[frame["msg_id"]]["body"]["payload"]
    line = frame["body"]["line"]
    assert order["node"] == frame["body"]["node"]
    for field in ("operation", "action", "target"):
        assert order[field] == line[field], (field, order[field], line[field])
    matched.add(frame["msg_id"])
durable = json.loads((directory / "steps.json").read_text())
assert len([step for step in durable if step["action"] == "route.probe"]) == 0
terminal = json.loads((directory / "terminal.json").read_text())["data"]
assert terminal["id"] == operation and terminal["kind"] == "route.target_set"
delivery_snapshot = json.loads((directory / "jetstream-deliveries.json").read_text())

assert any(frame["via"] == "jetstream" and frame["subject"] == "orbit.engine.start" for frame in engine)
if terminal["status"] == "succeeded":
    assert len(matched) == len(orders)
    assert all(step["status"] == "done" for step in durable)
    [publication] = [
        order for order in orders if "caddy_publication" in order["body"]["payload"]["input"]
    ]
    assert publication["body"]["payload"]["input"]["caddy_publication"]["replace"] == "if_different"
    [published] = [receipt for receipt in receipts if receipt["msg_id"] == publication["msg_id"]]
    assert published["body"]["line"]["status"] == "applied"

print(json.dumps({
    "operation_id": operation, "terminal": terminal["status"],
    "signed_orders": len(orders), "authenticated_receipts": len(receipts),
    "matched_order_ids": sorted(matched), "actions": collections.Counter(
        frame["body"]["payload"]["action"] for frame in orders
    ),
    "engine_frames": engine, "delivery_snapshot": delivery_snapshot,
}, indent=2))
