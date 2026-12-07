#!/usr/bin/env python3
"""Slice 6 prod-nodes proof on a fan-out clone. Runs as root in the clone after inner-nodes.sh and fixture.sh.

Never prints the Gateway token. Every step prints one line; the request loops' logs are summed up at the end.
"""
import json, subprocess, sys, time, urllib.request

B = "http://10.232.2.11:8080/api/v1"
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
TOKEN = subprocess.run(["incus", "exec", "gateway", "--", "sed", "-n", "s/^ORBIT_TOKEN=//p", "/etc/orbit/gateway.env"],
                       capture_output=True, text=True, check=True).stdout.strip()
ADDR = {"s6n-edge": "10.232.2.21", "s6n-edge2": "10.232.2.23", "s6n-services": "10.232.2.24"}
PUBLIC = ["shop.example.com", "www.example.com", "sync.example.app"]
PRIVATE = ["recall.orbit", "vault.orbit", "executor.orbit", "swamp.orbit"]
STORAGE = "/var/lib/caddy/.local/share/caddy/certificates"


def log(msg):
    print(time.strftime("%H:%M:%S"), msg, flush=True)


def api(method, path, body=None):
    req = urllib.request.Request(B + path, method=method, data=None if body is None else json.dumps(body).encode(),
                                 headers={"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, json.load(r)
    except urllib.error.HTTPError as e:
        return e.code, json.load(e)


def sh(node, cmd):
    return subprocess.run(["incus", "exec", node, "--", "sh", "-c", cmd], capture_output=True, text=True).stdout.strip()


def follow(op, limit=900):
    t0 = time.monotonic()
    while time.monotonic() - t0 < limit:
        _, body = api("GET", f"/operations/{op}")
        if body["data"]["status"] != "running":
            return body["data"], time.monotonic() - t0
        time.sleep(0.5)
    raise SystemExit(f"operation {op} still running after {limit}s")


def run(method, path, body=None, expect="succeeded", limit=900):
    status, res = api(method, path, body)
    if status != 202:
        raise SystemExit(f"{method} {path} -> {status} {json.dumps(res)}")
    op, secs = follow(res["data"]["id"], limit)
    log(f"{method} {path}: {op['kind']} {op['status']} in {secs:.1f}s")
    if op["status"] != expect:
        raise SystemExit(json.dumps(op, indent=1))
    return op


def served(node_ip, domains):
    out = {}
    for d in domains:
        fp = sh("s6n-router", f"echo | openssl s_client -connect {node_ip}:443 -servername {d} 2>/dev/null "
                              f"| openssl x509 -noout -fingerprint -sha256 2>/dev/null")
        out[d] = fp.split("=", 1)[-1]
    return out


def answers(node_ip, domains):
    return {d: sh("s6n-router", f"curl -sk --noproxy '*' --resolve {d}:443:{node_ip} https://{d}/") for d in domains}


def fingerprint(node):
    return sh(node, "ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub").split()[1]


LOOP = r'''
import socket, ssl, struct, subprocess, sys, time, os, random
names, fixed, out = sys.argv[1].split(","), sys.argv[2], sys.argv[3]
def resolve(name):
    q = struct.pack(">HHHHHH", random.randint(0, 65535), 0x0100, 1, 0, 0, 0)
    q += b"".join(bytes([len(l)]) + l.encode() for l in name.split(".")) + b"\0\0\1\0\1"
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2); s.sendto(q, ("10.232.2.22", 53))
    m = s.recv(1500); return ".".join(str(b) for b in m[-4:])
with open(out, "a") as f:
    while not os.path.exists(out + ".stop"):
        for n in names:
            ip = fixed if fixed != "dns" else resolve(n)
            r = subprocess.run(["curl", "-sk", "--noproxy", "*", "-m", "5", "-o", "/dev/null", "-w", "%{http_code}",
                                "--resolve", f"{n}:443:{ip}", f"https://{n}/"], capture_output=True, text=True)
            f.write(f"{time.time():.2f} {n} {ip} {r.stdout or 'ERR'}\n"); f.flush()
        time.sleep(0.1)
'''


def loop_start(name, names, target):
    path = f"/root/loop-{name}.log"
    sh("s6n-router", f"rm -f {path} {path}.stop")
    subprocess.run(["incus", "file", "push", "-", "s6n-router/root/loop.py"], input=LOOP, text=True, check=True)
    subprocess.Popen(["incus", "exec", "s6n-router", "--", "python3", "/root/loop.py", ",".join(names), target, path],
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return path


def loop_stop(path):
    sh("s6n-router", f"touch {path}.stop")
    time.sleep(1.5)
    lines = sh("s6n-router", f"cat {path}").splitlines()
    bad = [l for l in lines if not l.endswith(" 200")]
    log(f"request loop {path}: {len(lines)} requests, {len(bad)} not 200" + (f": {bad[:5]}" if bad else ""))
    return len(lines), bad


def main():
    # 1. node:add with recorded host keys.
    ops = {}
    for n in ["s6n-edge", "s6n-services", "s6n-edge2"]:
        status, res = api("GET", f"/nodes/{n}")
        if status == 200 and res["data"]["online"]:
            log(f"{n} is an online node already")
            continue
        body = {"name": n, "host": ADDR[n], "ssh_host_fingerprint": fingerprint(n)}
        if n != "s6n-edge2":
            # The node's own Caddy holds 80 and 443; Orbit's ports stay off them (README, shared nodes).
            body.update({"http_port": 8081, "https_port": 8444})
        status, res = api("POST", "/nodes", body)
        log(f"node:add {n} -> {status}, host key {body['ssh_host_fingerprint']}")
        ops[n] = res["data"]["id"]
    for n, op in ops.items():
        o, secs = follow(op)
        log(f"node:add {n}: {o['status']} in {secs:.1f}s; error {o.get('error')}")
        if o["status"] != "succeeded":
            raise SystemExit(json.dumps(o, indent=1))

    # 2. Ingress adoption with a request loop through the ingress.
    before = served("10.232.2.21", PUBLIC)
    store = sh("s6n-edge", f"cd {STORAGE} && find . -type f | sort | xargs sha256sum | sha256sum")
    original = sh("s6n-edge", "sha256sum /etc/caddy/Caddyfile").split()[0]
    loop = loop_start("adopt", PUBLIC, "10.232.2.21")
    time.sleep(3)
    adopt = run("POST", "/nodes/s6n-edge/caddy/adopt")
    after = served("10.232.2.21", PUBLIC)
    log(f"adopt result: backup {adopt['result']['backup']} at {adopt['result']['backup_path']}")
    log(f"served certificates unchanged: {before == after} {after}")
    log(f"certificate storage unchanged: {store == sh('s6n-edge', f'cd {STORAGE} && find . -type f | sort | xargs sha256sum | sha256sum')}")
    _, show = api("GET", "/nodes/s6n-edge/caddy")
    a = show["data"]["adoption"]
    log(f"recorded: status {a['status']}, sites {[(s['name'], s['upstreams']) for s in a['sites']]}")
    log(f"recorded certificates: {[(c['domain'], c['issuer'], c['not_after']) for c in a['certificates']]}")
    log(f"answers after adoption: {answers('10.232.2.21', PUBLIC)}")
    log("Caddy log, ACME orders since start: " + (sh("s6n-edge", "journalctl -u caddy --no-pager | grep -c -i 'obtaining certificate\\|obtain certificate\\|certificate obtained'") or "0"))

    # 3. One Project switches to Omega's app-prod Caddy on its own port, in one reload, and back.
    run("PUT", "/nodes/s6n-edge/caddy/sites/route-389", {"upstreams": ["https://10.232.2.22:8444"]})
    log(f"after the switch: {answers('10.232.2.21', PUBLIC)}")
    run("PUT", "/nodes/s6n-edge/caddy/sites/route-389", {"upstreams": ["https://10.232.2.22"]})
    log(f"after switching back: {answers('10.232.2.21', PUBLIC)}")

    # 4. Rollback: the backup in one reload.
    run("POST", "/nodes/s6n-edge/caddy/restore")
    log(f"Caddyfile is the original again: {sh('s6n-edge', 'sha256sum /etc/caddy/Caddyfile').split()[0] == original}")
    log(f"served certificates unchanged after restore: {served('10.232.2.21', PUBLIC) == before}")
    time.sleep(2)
    loop_stop(loop)

    # 5. Services: the same for its private sites.
    sbefore = served("10.232.2.24", PRIVATE)
    sloop = loop_start("services", PRIVATE, "10.232.2.24")
    time.sleep(2)
    run("POST", "/nodes/s6n-services/caddy/adopt")
    log(f"services served unchanged: {served('10.232.2.24', PRIVATE) == sbefore}; answers {answers('10.232.2.24', PRIVATE)}")
    run("POST", "/nodes/s6n-services/caddy/restore")
    run("POST", "/nodes/s6n-services/caddy/adopt")
    time.sleep(2)
    loop_stop(sloop)

    # 6. Adopt the ingress again, give it the ingress role (nothing installed beside the adopted Caddy), and publish a
    # private Route through it, as the Router on the ingress node does.
    run("POST", "/nodes/s6n-edge/caddy/adopt")
    run("POST", "/nodes/s6n-edge/roles", {"role": "ingress"})
    log("units on s6n-edge: " + sh("s6n-edge", "systemctl list-units --no-pager --plain 'orbit*caddy*' 'caddy*' | grep -E 'caddy' | awk '{print $1, $3, $4}'"))
    suffix = sh("gateway", "sed -n 's/^ORBIT_DOMAIN_SUFFIX=//p' /etc/orbit/gateway.env") or "test"
    status, res = api("POST", "/routes", {"domain": f"shop-preview.{suffix}", "node": "s6n-edge",
                                          "upstream": "https://10.232.2.22:8444"})
    if status == 202:
        o, _ = follow(res["data"]["id"])
        log(f"private Route shop-preview.{suffix} on the adopted ingress: {o['status']}; files "
            + sh("s6n-edge", "ls /etc/orbit/caddy/sites/ | tr '\\n' ' '"))
    else:
        log(f"private Route create -> {status} {res}")

    # 7. node:role:relocate ingress to s6n-edge2 with the public DNS watch; clients resolve through public DNS.
    rloop = loop_start("relocate", PUBLIC, "dns")
    time.sleep(2)
    status, res = api("POST", "/nodes/s6n-edge2/roles/ingress/relocate", {"force": True})
    log(f"relocate -> {status}")
    if status != 202:
        raise SystemExit(json.dumps(res))
    op = res["data"]["id"]
    time.sleep(25)
    o = api("GET", f"/operations/{op}")[1]["data"]
    log(f"relocate before DNS changes: {o['status']} (the watch waits; the old ingress serves)")
    log(f"edge2 marked answer: {sh('s6n-router', 'curl -sk --noproxy * -D - -o /dev/null --resolve shop.example.com:443:10.232.2.23 https://shop.example.com/ | grep -i orbit-ingress')}")
    sh("s6n-router", "sed -i 's/10.232.2.21/10.232.2.23/' /etc/s6n-dns.conf && systemctl restart s6n-dns")
    log("public DNS now names s6n-edge2")
    o, secs = follow(op, 900)
    log(f"relocate: {o['status']} after {secs:.0f}s more; error {o.get('error')}")
    if o["result"]:
        log(f"watch: {o['result'].get('watch')}")
    log(f"answers through s6n-edge2: {answers('10.232.2.23', PUBLIC)}")
    log(f"answers through s6n-edge (withdrawn): {answers('10.232.2.21', PUBLIC)}")
    log(f"roles: edge {api('GET', '/nodes/s6n-edge/roles')[1]['data']}, edge2 {api('GET', '/nodes/s6n-edge2/roles')[1]['data']}")
    time.sleep(2)
    loop_stop(rloop)


if __name__ == "__main__":
    main()
