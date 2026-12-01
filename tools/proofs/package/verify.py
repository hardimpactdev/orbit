"""Verify the stored orders and package receipts using the two independently recorded public pins."""
import argparse
import base64
import hashlib
import json
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey


def decode(value):
    return base64.b64decode(value, validate=True)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def verify(packet, gateway_pin, executor_pin):
    gateway = Ed25519PublicKey.from_public_bytes(decode(gateway_pin))
    executor = Ed25519PublicKey.from_public_bytes(decode(executor_pin))
    require(executor_pin != gateway_pin, "identical keys")
    seqs = set()
    reads = 0
    for case in packet["cases"]:
        if "exchange" not in case:
            continue
        exchange = case["exchange"]
        wire = exchange["signed_wire"]
        payload, signature = [decode(part) for part in wire.split(".")]
        gateway.verify(signature, payload)
        order = json.loads(payload)
        require(order == exchange["order"] and order["node"] == order["target"] == "2", "order identity")
        receipt = exchange["stored_receipt"]
        if order["action"] == "package.read":
            require(receipt is None and exchange["transport"] == "core-read", "read transport")
            reads += 1
            continue
        require(order["action"] == "package.ensure" and receipt["stream"] == "RECEIPTS", "mutation transport")
        raw_headers = decode(receipt["headers_base64"]).decode("ascii").split("\r\n")
        require(raw_headers[0] == "NATS/1.0", "invalid stored headers")
        headers = {}
        for line in filter(None, raw_headers[1:]):
            key, value = line.split(":", 1)
            require(key not in headers, "duplicate header")
            headers[key] = value.strip()
        body = decode(receipt["body_base64"])
        subject, nonce = receipt["subject"], headers["Nats-Msg-Id"]
        require(subject == "orbit.receipts.2" and nonce == order["nonce"] == receipt["msg_id"], "receipt correlation")
        digest = hashlib.sha256(wire.encode()).hexdigest()
        prefix = "\0".join(("package-receipt-v1", subject, nonce, digest, "")).encode()
        executor.verify(decode(headers["Package-Receipt-Ed25519-V1"]), prefix + body)
        line = json.loads(body)["line"]
        require(line == exchange["receipt"] and json.loads(body)["node"] == order["node"], "receipt projection")
        require(all(line[k] == order[k] for k in ("operation", "target", "action")), "receipt identity")
        require(receipt["seq"] not in seqs, "duplicate sequence")
        seqs.add(receipt["seq"])
    return len(seqs), reads


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("packet", type=Path)
    parser.add_argument("gateway_public_key")
    parser.add_argument("executor_public_key")
    args = parser.parse_args()
    mutations, reads = verify(json.loads(args.packet.read_text()), args.gateway_public_key, args.executor_public_key)
    print(f"{mutations} stored mutation signatures and {reads + mutations} order signatures verified; {reads} core reads")
