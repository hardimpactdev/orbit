#!/usr/bin/env python3
"""One-time import of the old Gateway's WireGuard peers and private DNS into the Omega Gateway.

Gathers, once:
  - the old Gateway's nodes (GET <old>/api/nodes, run from a fleet node that sees every node);
  - from the vpn node: the `Address` and `ListenPort` lines of /etc/wireguard/orbit.conf and the private DNS catalog
    /var/lib/orbit/private-dns/catalog.json;
  - from one peer: the `Endpoint` line of /etc/wireguard/orbit.conf and lines 3 and on of /etc/wireguard/orbit.dns-link;
and posts them to the Omega Gateway's POST /api/v1/vpn/import, which maps them (dev/vpn-contract.md).

Only those lines leave a node: the remote commands select them, so no private key is read or sent. Tokens are read
from files and never printed. The hub key itself moves on the vpn node with move-hub-key.sh.

  vpn-import.py --fixture DIR --dry-run                     # build the body from fixture files and print it
  vpn-import.py --fixture DIR --omega URL --omega-token-file F
  vpn-import.py --old URL --old-token-file F --vpn-ssh root@HUB --peer-ssh root@PEER --omega URL --omega-token-file F
"""

import argparse
import json
import re
import subprocess
import sys
import urllib.request

HUB_CONF = "/etc/wireguard/orbit.conf"
DNS_LINK = "/etc/wireguard/orbit.dns-link"
CATALOG = "/var/lib/orbit/private-dns/catalog.json"


def conf_values(text, keys):
    """The `Key = value` lines of a wg-quick file for `keys` only; the first of each."""
    found = {}
    for line in text.splitlines():
        m = re.match(r"^\s*([A-Za-z]+)\s*=\s*(.*?)\s*$", line)
        if m and m.group(1) in keys and m.group(1) not in found:
            found[m.group(1)] = m.group(2)
    missing = [k for k in keys if k not in found]
    if missing:
        raise SystemExit(f"vpn-import: {', '.join(missing)} missing")
    return found


def dns_link_domains(text):
    """Lines 3 and on of orbit.dns-link: the routing domains."""
    return [line.strip().lstrip("~") for line in text.splitlines()[2:] if line.strip()]


def body(nodes, hub_conf, peer_conf, dns_link, catalog):
    hub = conf_values(hub_conf, ["Address", "ListenPort"])
    peer = conf_values(peer_conf, ["Endpoint"])
    return {
        "hub": {
            "address": hub["Address"],
            "listen_port": int(hub["ListenPort"]),
            "endpoint": peer["Endpoint"],
        },
        "nodes": [
            {k: n.get(k) for k in ("id", "name", "status", "wireguard_ip", "wireguard_public_key", "roles")}
            for n in nodes
        ],
        "catalog": catalog,
        "domains": dns_link_domains(dns_link),
    }


def read_fixture(directory):
    def text(name):
        with open(f"{directory}/{name}", encoding="utf-8") as f:
            return f.read()

    # The fixture holds whole files; only the selected lines go on, as on a node.
    return body(
        json.loads(text("nodes.json"))["data"],
        "\n".join(l for l in text("hub.conf").splitlines() if re.match(r"^\s*(Address|ListenPort)\s*=", l)),
        "\n".join(l for l in text("peer.conf").splitlines() if re.match(r"^\s*Endpoint\s*=", l)),
        text("dns-link"),
        json.loads(text("catalog.json")),
    )


def ssh(target, command):
    out = subprocess.run(["ssh", "-o", "BatchMode=yes", target, command], check=True, capture_output=True, text=True)
    return out.stdout


def token(path):
    with open(path, encoding="utf-8") as f:
        return f.read().strip()


def request(method, url, bearer, payload=None):
    data = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("Authorization", f"Bearer {bearer}")
    req.add_header("Accept", "application/json")
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as res:
            return res.status, json.loads(res.read() or b"null")
    except urllib.error.HTTPError as err:
        return err.code, json.loads(err.read() or b"null")


def read_live(args):
    status, nodes = request("GET", f"{args.old.rstrip('/')}/api/nodes", token(args.old_token_file))
    if status != 200:
        raise SystemExit(f"vpn-import: the old Gateway answered {status}")
    return body(
        nodes["data"],
        ssh(args.vpn_ssh, f"grep -E '^[[:space:]]*(Address|ListenPort)[[:space:]]*=' {HUB_CONF}"),
        ssh(args.peer_ssh, f"grep -E '^[[:space:]]*Endpoint[[:space:]]*=' {HUB_CONF}"),
        ssh(args.peer_ssh, f"cat {DNS_LINK}"),
        json.loads(ssh(args.vpn_ssh, f"cat {CATALOG}")),
    )


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--fixture")
    p.add_argument("--old")
    p.add_argument("--old-token-file")
    p.add_argument("--vpn-ssh")
    p.add_argument("--peer-ssh")
    p.add_argument("--omega")
    p.add_argument("--omega-token-file")
    p.add_argument("--dry-run", action="store_true")
    args = p.parse_args(argv)
    if args.fixture:
        payload = read_fixture(args.fixture)
    elif args.old and args.old_token_file and args.vpn_ssh and args.peer_ssh:
        payload = read_live(args)
    else:
        p.error("give --fixture, or --old, --old-token-file, --vpn-ssh and --peer-ssh")
    if args.dry_run:
        json.dump(payload, sys.stdout, indent=1, sort_keys=True)
        print()
        return 0
    if not (args.omega and args.omega_token_file):
        p.error("give --omega and --omega-token-file, or --dry-run")
    status, res = request("POST", f"{args.omega.rstrip('/')}/api/v1/vpn/import", token(args.omega_token_file), payload)
    json.dump(res, sys.stdout, indent=1)
    print()
    return 0 if status == 200 else 1


if __name__ == "__main__":
    sys.exit(main())
