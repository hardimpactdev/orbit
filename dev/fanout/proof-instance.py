#!/usr/bin/env python3
"""Instance proof in a base clone: a small Laravel app on the inner app-dev, through the proxy. Runs as root in the clone
(fanout-x.sh --root, or incus exec). The bearer token is read from the inner gateway's gateway.env and never printed.

Creates the laravel-app Project `proof-laravel` (laravel/laravel, branch 10.x: the pinned static PHP has no mbregex, which
Laravel 11 and later need), a `composer install` setup step, and its `default` Instance on app-dev. Then it checks that the
Instance answers GET / with the Laravel page from the node, and destroys the Instance and the Project (--keep leaves them).
"""
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request

API = "http://10.232.2.11:8080/api/v1"
NODE = "app-dev"
SLUG = "proof-laravel"
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
TOKEN = subprocess.run(["incus", "exec", "gateway", "--", "sed", "-n", "s/^ORBIT_TOKEN=//p", "/etc/orbit/gateway.env"],
                       capture_output=True, text=True, check=True).stdout.strip()


def api(method, path, body=None):
    req = urllib.request.Request(API + path, method=method, data=None if body is None else json.dumps(body).encode(),
                                 headers={"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            text = r.read()
            return r.status, json.loads(text) if text else {}
    except urllib.error.HTTPError as e:
        return e.code, json.load(e)


def need(status, body, ok, what):
    if status not in ok:
        sys.exit(f"{what}: {status} {json.dumps(body)}")
    return body


def follow(op, what, bound=1200):
    t0 = time.monotonic()
    while time.monotonic() - t0 < bound:
        _, b = api("GET", f"/operations/{op}")
        d = b["data"]
        if d["status"] not in ("running", "pending"):
            print(f"{what}: {d['kind']} {d['status']} in {time.monotonic() - t0:.0f}s")
            if d["status"] != "succeeded":
                print(json.dumps({k: d.get(k) for k in ("error_code", "error", "progress")}, indent=1))
                sys.exit(1)
            return d
        time.sleep(2)
    sys.exit(f"{what}: still running after {bound}s")


t0 = time.monotonic()
need(*api("POST", "/projects", {"slug": SLUG, "type": "laravel-app", "repository_url": "https://github.com/laravel/laravel.git",
                                "root": "public", "default_branch": "10.x"}), (200, 201), "project:create")
status, steps = api("GET", f"/projects/{SLUG}/setup-steps")
if not any(s["name"] == "composer" for s in steps.get("data", [])):
    need(*api("POST", f"/projects/{SLUG}/setup-steps", {
        "name": "composer", "timeout_seconds": 400, "inputs": ["composer.json"],
        # Laravel 10 has advisories Composer blocks by default; this throwaway proof installs it anyway.
        "command": "composer config audit.block-insecure false && composer install --no-interaction --prefer-dist --no-progress"}),
        (200, 201), "setup-step:create")
b = need(*api("POST", "/instances", {"project": SLUG, "node": NODE, "name": "default"}), (202,), "instance:create")
op = follow(b["data"]["id"], "instance:create")
print("phases:", json.dumps((op.get("result") or {}).get("seconds")))
status, inst = api("GET", "/instances?project=" + SLUG)
i = inst["data"][0]
print(f"instance {i['id']} {i['status']} container {i.get('container')} address {i.get('address')}")
probe = subprocess.run(["incus", "exec", NODE, "--", "curl", "-sS", "--noproxy", "*", "-m", "20", "-o", "/tmp/page", "-w",
                        "%{http_code} %{size_download}", f"http://{i['address']}:8080/"], capture_output=True, text=True)
page = subprocess.run(["incus", "exec", NODE, "--", "grep", "-c", "Laravel", "/tmp/page"], capture_output=True, text=True)
print(f"GET http://{i['address']}:8080/ from {NODE}: {probe.stdout or probe.stderr.strip()}, 'Laravel' lines {page.stdout.strip()}")
ok = probe.stdout.startswith("200 ") and page.stdout.strip() not in ("", "0")
print(f"proof {'passed' if ok else 'FAILED'} in {time.monotonic() - t0:.0f}s")
if "--keep" not in sys.argv:
    b = need(*api("DELETE", f"/instances/{i['id']}"), (202,), "instance:destroy")
    follow(b["data"]["id"], "instance:destroy")
    print("project:destroy", api("DELETE", f"/projects/{SLUG}")[0])
sys.exit(0 if ok else 1)
