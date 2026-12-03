#!/usr/bin/env python3
"""Sign the disposable release fixture's manifest and checksums."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def encode(data):
    return base64.b64encode(data).decode()


def serialize(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()


def openssl(*args, data=None):
    return subprocess.run(
        ("openssl", *args), input=data, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, check=True,
    ).stdout


def sign(key, data):
    return openssl("dgst", "-sha256", "-sign", key, data=data)


def bundle(assets, identity, keys):
    ca, leaf, rekor = (keys / name for name in ("ca.key", "leaf.key", "rekor.key"))
    for key in (ca, leaf, rekor):
        openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", key)

    authority = keys / "authority.pem"
    openssl("req", "-new", "-x509", "-key", ca, "-subj", "/CN=Orbit release proof CA",
            "-days", "1", "-out", authority)
    extensions = keys / "leaf.cnf"
    extensions.write_text(
        f"subjectAltName=URI:{identity}\n"
        "1.3.6.1.4.1.57264.1.8=ASN1:UTF8String:https://token.actions.githubusercontent.com\n"
    )
    request = openssl("req", "-new", "-key", leaf, "-subj", "/CN=Orbit release proof")
    certificate = openssl("x509", "-req", "-CA", authority, "-CAkey", ca,
                          "-set_serial", "1", "-days", "1", "-extfile", extensions, data=request)
    der = openssl("x509", "-outform", "DER", data=certificate)
    authority_der = openssl("x509", "-in", authority, "-outform", "DER")
    rekor_der = openssl("pkey", "-in", rekor, "-pubout", "-outform", "DER")
    log_id = hashlib.sha256(rekor_der).digest()
    now = int(time.time())
    valid = {"start": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now))}
    payload_type = "application/vnd.in-toto+json"
    payload = serialize({
        "_type": "https://in-toto.io/Statement/v1",
        "predicateType": "https://slsa.dev/provenance/v1",
        "subject": [
            {"name": name, "digest": {"sha256": hashlib.sha256((assets / name).read_bytes()).hexdigest()}}
            for name in ("manifest.json", "SHA256SUMS")
        ],
    })
    envelope = f"DSSEv1 {len(payload_type)} {payload_type} {len(payload)} ".encode() + payload
    signature = sign(leaf, envelope)
    body = serialize({
        "apiVersion": "0.0.1",
        "kind": "dsse",
        "spec": {
            "payloadHash": {"algorithm": "sha256", "value": hashlib.sha256(payload).hexdigest()},
            "signatures": [{"signature": encode(signature), "verifier": encode(certificate)}],
        },
    })
    tree_root = encode(hashlib.sha256(b"\0" + body).digest())
    log_host = "rekor.release-proof.invalid"
    note = f"{log_host} - 1\n1\n{tree_root}\n"
    checkpoint = note + f"\n— {log_host} {encode(log_id[:4] + sign(rekor, note.encode()))}\n"
    promise = {"body": encode(body), "integratedTime": now, "logID": log_id.hex(), "logIndex": 0}
    entry = {
        "kindVersion": {"kind": "dsse", "version": "0.0.1"},
        "logId": {"keyId": encode(log_id)},
        "integratedTime": now,
        "logIndex": 0,
        "canonicalizedBody": encode(body),
        "inclusionPromise": {"signedEntryTimestamp": encode(sign(rekor, serialize(promise)))},
        "inclusionProof": {
            "rootHash": tree_root, "treeSize": 1, "logIndex": 0, "hashes": [],
            "checkpoint": {"envelope": checkpoint},
        },
    }
    provenance = {
        "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
        "verificationMaterial": {"certificate": {"rawBytes": encode(der)}, "tlogEntries": [entry]},
        "dsseEnvelope": {
            "payloadType": payload_type, "payload": encode(payload),
            "signatures": [{"sig": encode(signature)}],
        },
    }
    trust = {
        "certificateAuthorities": [
            {"certChain": {"certificates": [{"rawBytes": encode(authority_der)}]}, "validFor": valid},
        ],
        "tlogs": [{
            "baseUrl": f"https://{log_host}", "logId": {"keyId": encode(log_id)},
            "publicKey": {
                "rawBytes": encode(rekor_der), "keyDetails": "PKIX_ECDSA_P256_SHA_256", "validFor": valid,
            },
        }],
    }
    return provenance, trust


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("identity")
    args = parser.parse_args()
    os.umask(0o077)
    fixture = args.fixture.resolve()
    assets = fixture / "agent-assets"
    with tempfile.TemporaryDirectory(dir=fixture) as directory:
        provenance, trust = bundle(assets, args.identity, Path(directory))
    (assets / "provenance.sigstore.json").write_bytes(serialize(provenance))
    (fixture / "test-trusted-root.json").write_bytes(serialize(trust))


if __name__ == "__main__":
    main()
