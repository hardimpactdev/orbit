#!/usr/bin/env python3
"""The cluster family proof on a fan-out clone's inner fleet, all through the inner Gateway's API.

Runs as root in the clone. Fleet: app-dev and app-prod (members with a Route each), router (the Cluster Router),
vpn (the WireGuard hub and private DNS), gateway (the Gateway, and a stand-in for the old Orbit's Caddy).

Fixtures outside the cluster family (no Gateway path exists for them yet): a throwaway test root CA, each node's
WireGuard key made on the node and its public half written into the Gateway's database, and the member tunnels to
the hub written by hand (node.wireguard_converge has no Gateway caller yet). Tokens and keys are never printed.
"""
import json
import subprocess
import sys
import time

NET = "10.232.2"
NODES = {"app-dev": 12, "app-prod": 13, "router": 14, "vpn": 15}
PROXY = "http://10.232.2.1:3128"
NOPROXY = f"localhost,127.0.0.1,::1,{NET}.0/24"
T0 = time.time()


def log(*a):
    print(f"[{time.time() - T0:7.1f}s]", *a, flush=True)


def sh(*cmd, input=None, check=True):
    r = subprocess.run(cmd, input=input, capture_output=True, text=True)
    if check and r.returncode != 0:
        raise SystemExit(f"FAILED {' '.join(cmd)}: {r.stdout}{r.stderr}")
    return r


def inner(node, script, input=None, check=True):
    return sh("incus", "exec", node, "--", "bash", "-c", script, input=input, check=check)


def api(method, path, body=None):
    script = ("T=$(sed -n 's/^ORBIT_TOKEN=//p' /etc/orbit/gateway.env); "
              f"curl -sS -X {method} -H \"Authorization: Bearer $T\" -H 'Content-Type: application/json' "
              + ("--data-binary @- " if body is not None else "")
              + f"-w '\\n%{{http_code}}' http://127.0.0.1:8080/api/v1{path}")
    out = inner("gateway", script, input=json.dumps(body) if body is not None else None).stdout
    text, code = out.rsplit("\n", 1)
    return int(code), (json.loads(text) if text.strip() else None)


def expect(what, ok, detail=""):
    log(("PASS " if ok else "FAIL ") + what + (f" ({detail})" if detail else ""))
    if not ok:
        raise SystemExit(1)


def wait_op(code, body, what):
    expect(f"{what} accepted", code == 202, f"{code} {body}")
    op = body["data"]["id"]
    start = time.time()
    while True:
        _, b = api("GET", f"/operations/{op}")
        d = b["data"]
        if d["status"] != "running":
            took = time.time() - start
            expect(f"{what} {d['kind']} {d['status']} in {took:.1f}s", d["status"] == "succeeded", d.get("error") or "")
            return d.get("result")
        time.sleep(2)


def container(name, octet):
    if sh("incus", "info", name, check=False).returncode == 0:
        return
    pub = open("/home/agent/.ssh/omega-fleet.pub").read().strip()
    ci = f"""#cloud-config
bootcmd:
- mkdir -p /etc/apparmor.d/disable
- ln -sf /etc/apparmor.d/wg /etc/apparmor.d/disable/wg
- ln -sf /etc/apparmor.d/wg-quick /etc/apparmor.d/disable/wg-quick
users: []
disable_root: false
apt:
  http_proxy: {PROXY}
  https_proxy: {PROXY}
package_update: true
packages:
- openssh-server
write_files:
- path: /etc/ssh/sshd_config.d/60-cloudimg-settings.conf
  content: |
    PasswordAuthentication no
- path: /etc/systemd/system.conf.d/90-fleet-proxy.conf
  content: |
    [Manager]
    DefaultEnvironment="HTTP_PROXY={PROXY}" "HTTPS_PROXY={PROXY}" "NO_PROXY={NOPROXY}" "http_proxy={PROXY}" "https_proxy={PROXY}" "no_proxy={NOPROXY}"
- path: /root/.ssh/authorized_keys
  permissions: '0600'
  content: |
    {pub}
"""
    env = []
    for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]:
        env += ["-c", f"environment.{k}={PROXY}"]
    env += ["-c", f"environment.NO_PROXY={NOPROXY}", "-c", f"environment.no_proxy={NOPROXY}"]
    sh("incus", "init", "images:ubuntu/26.04/cloud", name, "-s", "inner", "--no-profiles",
       "-c", "boot.autostart=true", "-c", "security.nesting=true", "-c", "limits.cpu=1",
       "-c", "limits.memory=2GiB", "-c", f"user.omega.role={name}", *env)
    sh("incus", "config", "set", name, "cloud-init.user-data", "-", input=ci)
    sh("incus", "config", "device", "add", name, "eth0", "nic", "network=oe-nested", "name=eth0",
       f"ipv4.address={NET}.{octet}")
    sh("incus", "start", name)


def main():
    log("== fleet: router and vpn containers")
    for n in ("router", "vpn"):
        container(n, NODES[n])
    for n in ("router", "vpn"):
        inner(n, "cloud-init status --wait >/dev/null; systemctl is-active ssh.socket ssh | grep -qx active")

    log("== fixture: a fresh inner Gateway database (the old one moves aside)")
    inner("gateway", "set -a; . /etc/orbit/gateway.env; systemctl stop orbit-gateway; t=$(date +%s); "
                     "for f in \"$ORBIT_DB\" \"$ORBIT_DB-wal\" \"$ORBIT_DB-shm\"; do [ -e \"$f\" ] && mv \"$f\" \"$f.bak-$t\"; done; "
                     "systemctl start orbit-gateway; for i in $(seq 30); do curl -sf http://127.0.0.1:8080/health >/dev/null && break; sleep 1; done")

    log("== node:add")
    ops = []
    for n, octet in NODES.items():
        fp = inner(n, "ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub").stdout.split()[1]
        roles = ["vpn"] if n == "vpn" else []
        body = {"name": n, "host": f"{NET}.{octet}", "ssh_host_fingerprint": fp, "roles": roles}
        if inner(n, "id orbit", check=False).returncode == 0:
            # An earlier node:add closed root login; its login user has sudo.
            body["ssh_user"] = "orbit"
        code, b = api("POST", "/nodes", body)
        ops.append((n, code, b))
    for n, code, b in ops:
        wait_op(code, b, f"node:add {n}")
    _, nodes = api("GET", "/nodes")
    for n in nodes["data"]:
        log(f"node {n['name']} online={n['online']} roles={[(r['role'], r['status']) for r in n['roles']]}")

    log("== fixture: Caddy on the members through cluster.router_prepare, their app-dev role recorded active")
    # The inner fleet's roles stop at the runtime build (its /opt/orbit-runtime is a read-only mount), which is outside
    # the cluster family; Route create needs a Caddy role, so the role row is written directly.
    for n in ("app-dev", "app-prod"):
        code, b = api("POST", f"/nodes/{n}/actions", {"kind": "cluster.router_prepare", "params": {}})
        wait_op(code, b, f"Caddy on {n}")
        inner("gateway", "set -a; . /etc/orbit/gateway.env; python3 -c \"import sqlite3,os,sys,datetime;c=sqlite3.connect(os.environ['ORBIT_DB']);"
              "t=datetime.datetime.now(datetime.timezone.utc).isoformat();"
              "c.execute('insert or replace into node_roles (node, role, status, created_at) values (?, ?, ?, ?)',(sys.argv[1],'app-dev','active',t));c.commit()\" " + n)

    log("== addresses (node:update)")
    for n, octet in NODES.items():
        if n == "vpn":
            continue
        code, b = api("PATCH", f"/nodes/{n}", {"lan_ip": f"{NET}.{octet}", "wireguard_ip": f"10.6.0.{octet}"})
        expect(f"node:update {n} lan_ip and wireguard_ip", code == 200, f"{code} {b}")

    log("== fixture: test root CA, imported with ca:import (key on stdin)")
    inner("gateway", """set -e; install -d -m 755 /etc/orbit/proof-ca; cd /etc/orbit/proof-ca
      [ -f root.pem ] || openssl req -x509 -newkey rsa:4096 -nodes -days 30 -subj '/CN=Orbit Proof Root' \
        -addext basicConstraints=critical,CA:TRUE -keyout root.key -out root.pem 2>/dev/null
      chmod 600 root.key; chmod 644 root.pem""")
    r = inner("gateway", "set -a; . /etc/orbit/gateway.env; set +a; "
              "runuser -u orbit-gateway -- /opt/orbit-runtime/current/bin/orbit-gateway ca:import /etc/orbit/proof-ca/root.pem "
              "< /etc/orbit/proof-ca/root.key", check=False)
    expect("ca:import stores the root", r.returncode == 0, (r.stdout + r.stderr).strip().splitlines()[-1:])
    code, b = api("GET", "/ca/root")
    expect("GET /ca/root answers the certificate only", code == 200 and "PRIVATE" not in json.dumps(b))
    root = b["data"]["certificate"]
    raw = inner("gateway", "set -a; . /etc/orbit/gateway.env; python3 -c \"import sqlite3,os;"
                "print(sqlite3.connect(os.environ['ORBIT_DB']).execute('select private_key from certificate_authority').fetchone()[0][:40])\"").stdout
    expect("the CA key is encrypted at rest", "PRIVATE" not in raw)
    for n in NODES:
        inner(n, "cat > /root/proof-root.pem", input=root + "\n")

    log("== fixture: WireGuard keys made on each node, public halves into the Gateway")
    for n in ("app-dev", "app-prod", "router"):
        inner(n, "command -v wg >/dev/null || DEBIAN_FRONTEND=noninteractive apt-get install -y -q wireguard-tools bind9-dnsutils >/dev/null; "
                 "install -d -m 700 /etc/wireguard; [ -f /etc/wireguard/proof.key ] || (umask 077; wg genkey > /etc/wireguard/proof.key)")
        pub = inner(n, "wg pubkey < /etc/wireguard/proof.key").stdout.strip()
        inner("gateway", "set -a; . /etc/orbit/gateway.env; python3 -c \"import sqlite3,os,sys;c=sqlite3.connect(os.environ['ORBIT_DB']);"
              "c.execute('update nodes set wireguard_public_key=? where name=?',(sys.argv[1],sys.argv[2]));c.commit()\" " + f"'{pub}' '{n}'")
    inner("vpn", "command -v dig >/dev/null || DEBIAN_FRONTEND=noninteractive apt-get install -y -q bind9-dnsutils >/dev/null")

    log("== fixture: member web listeners and a stand-in old Orbit Caddy")
    for n in ("app-dev", "app-prod"):
        inner(n, f"install -d /srv/proof; echo 'served by {n}' > /srv/proof/index.html; "
                 "systemctl is-active proof-web >/dev/null || systemd-run --unit proof-web python3 -m http.server 9000 --bind 127.0.0.1 --directory /srv/proof")
    inner("gateway", """set -e; cd /etc/orbit/proof-ca
      [ -f legacy.pem ] || { openssl req -new -newkey rsa:2048 -nodes -subj /CN=legacy.test -keyout legacy.key -out legacy.csr 2>/dev/null
        printf 'subjectAltName=DNS:legacy.test\\nextendedKeyUsage=serverAuth\\n' > legacy.ext
        openssl x509 -req -in legacy.csr -CA root.pem -CAkey root.key -days 30 -set_serial 7 -extfile legacy.ext -out legacy.pem 2>/dev/null; }
      systemctl is-active proof-old-orbit >/dev/null || systemd-run --unit proof-old-orbit openssl s_server -accept 9443 -cert /etc/orbit/proof-ca/legacy.pem -key /etc/orbit/proof-ca/legacy.key -www -quiet""")

    log("== Routes on the members (private, node scope)")
    _, routes = api("GET", "/routes")
    have = {r["domain"] for r in routes["data"]}
    for domain, n in (("shop.orbit", "app-dev"), ("blog.orbit", "app-prod")):
        if domain not in have:
            code, b = api("POST", "/routes", {"domain": domain, "node": n, "upstream": "http://127.0.0.1:9000"})
            wait_op(code, b, f"route:create {domain}")

    log("== cluster:create, node add, router set, activate")
    code, b = api("POST", "/clusters", {"name": "lab", "tld": "test", "old_orbit_upstream": f"{NET}.11:9443"})
    expect("cluster:create", code == 201, f"{code} {b}")
    cid = b["data"]["id"]
    for n in ("app-dev", "app-prod", "router"):
        code, b = api("PUT", f"/clusters/{cid}/nodes/{n}")
        expect(f"cluster:node:add {n} (inactive: at once)", code == 200, f"{code} {b}")
    code, b = api("PUT", f"/clusters/{cid}/router/router")
    wait_op(code, b, "cluster:router:set router")
    code, b = api("POST", f"/clusters/{cid}/activate")
    res = wait_op(code, b, "cluster:activate")
    log("activate result:", json.dumps(res)[:600])

    log("== fixture: member tunnels to the hub")
    hub = inner("vpn", "wg show interfaces").stdout.split()[0]
    hub_key = inner("vpn", f"wg show {hub} public-key").stdout.strip()
    log(f"hub interface {hub}, peers:", inner("vpn", f"wg show {hub} peers | wc -l").stdout.strip())
    for n in ("app-dev", "app-prod", "router"):
        conf = (f"[Interface]\nAddress = 10.6.0.{NODES[n]}/24\nPostUp = wg set %i private-key /etc/wireguard/proof.key\n\n"
                f"[Peer]\nPublicKey = {hub_key}\nEndpoint = {NET}.15:51820\nAllowedIPs = 10.6.0.0/24\nPersistentKeepalive = 5\n")
        inner(n, "cat > /etc/wireguard/proof.conf; chmod 600 /etc/wireguard/proof.conf; "
                 "wg-quick down proof >/dev/null 2>&1; wg-quick up proof >/dev/null 2>&1", input=conf)
    time.sleep(3)

    def dig(node, name):
        return inner(node, f"dig +short +time=2 +tries=2 @10.6.0.1 {name}").stdout.strip()

    def get(node, name, address, extra=""):
        r = inner(node, f"curl -sS --noproxy '*' --max-time 8 --cacert /root/proof-root.pem {extra} --resolve {name}:443:{address} "
                        f"-w ' HTTP%{{http_code}}' https://{name}/", check=False)
        return (r.stdout + r.stderr).strip()

    def serving(r=14, client="app-dev", member=("blog.orbit", 13)):
        a = dig(client, "shop.orbit")
        expect(f"{client} (member with LAN) resolves shop.orbit to the Router's LAN address", a == f"{NET}.{r}", a)
        a = dig(client, "anything.test")
        expect(f"{client} resolves a name below the Cluster TLD to the Router", a == f"{NET}.{r}", a)
        a = dig("vpn", "blog.orbit")
        expect("a requester outside the Cluster gets the Router's WireGuard address", a == f"10.6.0.{r}", a)
        out = get(client, "shop.orbit", f"{NET}.{r}")
        expect("shop.orbit answers over HTTPS through the Router (Orbit root verifies)", "served by app-dev" in out and "HTTP200" in out, out)
        out = get(client, "blog.orbit", f"{NET}.{r}")
        expect("blog.orbit (on app-prod) answers through the Router", "served by app-prod" in out and "HTTP200" in out, out)
        out = get(client, "legacy.old.test", f"{NET}.{r}")
        expect("legacy.old.test reaches the old Orbit's Caddy as legacy.test", "HTTP200" in out and "s_server" in out, out[:120])
        out = get(client, member[0], f"{NET}.{member[1]}")
        expect(f"a direct visit to the member ({member[0]}) gets 421", "HTTP421" in out, out[:120])
        r = inner("gateway", f"curl -sS --noproxy '*' --max-time 5 -k --resolve shop.orbit:443:{NET}.{r} https://shop.orbit/", check=False)
        expect("a non-member's connection to the Router is refused", r.returncode != 0, (r.stderr or r.stdout).strip()[:120])

    serving()

    log("== cluster:deactivate")
    code, b = api("POST", f"/clusters/{cid}/deactivate")
    wait_op(code, b, "cluster:deactivate")
    a = dig("app-dev", "shop.orbit")
    expect("after deactivate shop.orbit resolves to its member's WireGuard address", a == "10.6.0.12", a)
    a = dig("app-dev", "anything.test")
    expect("after deactivate the Cluster TLD has no answer", a == "", a)
    out = get("app-dev", "blog.orbit", f"{NET}.13", "-k")
    expect("after deactivate the member serves directly", "served by app-prod" in out and "HTTP200" in out, out)
    out = get("app-dev", "shop.orbit", f"{NET}.14", "-k")
    expect("after deactivate the Router serves nothing", "served by" not in out, out[:120])
    code, b = api("POST", f"/clusters/{cid}/deactivate")
    expect("deactivate again is skipped", code == 200 and b.get("meta", {}).get("skipped") == "cluster.state_unchanged", f"{code}")

    log("== cluster:activate again")
    code, b = api("POST", f"/clusters/{cid}/activate")
    wait_op(code, b, "cluster:activate (again)")
    serving()

    log("== cluster:router:set app-prod on the active Cluster (a replacement), then back to router")
    code, b = api("PUT", f"/clusters/{cid}/router/app-prod")
    res = wait_op(code, b, "cluster:router:set app-prod (replace router)")
    expect("the old Router's sites were withdrawn", (res or {}).get("withdrawn", {}).get("node") == "router", json.dumps(res)[:200])
    files = inner("router", "ls /etc/orbit/caddy/sites/ 2>/dev/null | grep -c '^router-' || true").stdout.strip()
    expect("the old Router holds no Router site", files == "0", files)
    serving(r=13, member=("shop.orbit", 12))
    code, b = api("PUT", f"/clusters/{cid}/router/router")
    wait_op(code, b, "cluster:router:set router (replace app-prod)")
    serving()

    log("== cluster:deactivate, cluster:router:unset, node remove, destroy")
    code, b = api("POST", f"/clusters/{cid}/deactivate")
    wait_op(code, b, "cluster:deactivate")
    code, b = api("DELETE", f"/clusters/{cid}/router", {"force": True})
    wait_op(code, b, "cluster:router:unset")
    files = inner("router", "ls /etc/orbit/caddy/sites/ 2>/dev/null | grep -c '^router-' || true").stdout.strip()
    expect("the Router holds no Router site", files == "0", files)
    for n in ("app-dev", "app-prod", "router"):
        code, b = api("DELETE", f"/clusters/{cid}/nodes/{n}", {"force": True})
        expect(f"cluster:node:remove {n}", code == 200, f"{code} {b}")
    code, b = api("DELETE", f"/clusters/{cid}")
    expect("cluster:destroy", code == 200, f"{code} {b}")
    out = get("app-dev", "blog.orbit", f"{NET}.13", "-k")
    expect("the members serve directly after the Cluster is gone", "served by app-prod" in out and "HTTP200" in out, out)

    log("== no Operation holds the CA key or a node key")
    _, ops = api("GET", "/operations?limit=200")
    text = json.dumps(ops)
    expect("Operations hold no private key", "PRIVATE KEY" not in text)
    log("ALL PASSED")


if __name__ == "__main__":
    main()
