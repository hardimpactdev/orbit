#!/usr/bin/env python3
"""One-way Project import from the running Orbit into an Omega Gateway. Nothing is written to the running Orbit.

Three steps, each its own subcommand, because they run where their side is reachable:

  plan     On Beast. Reads the running Orbit's Gateway through the `orbit` CLI (read commands only: project:list,
           instance:list, route:list, node:list, instance:setup-step:list, project:dev-deploy-step:list, process:list,
           process:show) and reads the old default's seed snapshot name from Incus (read only). Writes plan.json.
  export   On Beast. For each Project whose default is adopted: a full copy of the old default's existing seed snapshot
           into a stopped staging container (project `default`, pool `orbit-tasks`: another pool, so no ZFS clone keeps
           the old snapshot alive), stripped of its NIC and other devices and of every unit file the old Orbit wrote, then
           `incus export` to <archives>/<slug>.tar.zst and the staging container removed. The old Instance is never
           stopped, snapshotted or changed: the copy reads a snapshot that already exists.
  apply    Anywhere the Omega Gateway answers. With --dry-run it reads the Gateway and reports per Project what it would
           create and whether the seed is adopted or created fresh; without it, it creates the Project, its setup steps,
           dev deploy steps and Project processes, its default (from the uploaded seed archive, or fresh), and its Routes.
           Every create is idempotent: a second run creates what is missing and changes nothing else.

The token is read from a file and never printed. See dev/import/README.md.
"""
import argparse
import http.client
import json
import os
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

# The 38 Projects of slice 4 (decision 2026-12-07).
PROJECTS = (
    "dlf dlf-leden conn recall operator conn-radar superheroicons conn-panel-ui orbit-panel launch-ui mealou hauzer "
    "nckrtl ditis-hr fitta house-italy servauto-app servauto-training horizon-new-dawn-website horizon-new-dawn "
    "treadmill-website orbit-website operator-website launch launch-starter-kit platform11 srpm tankwerk lindaretel "
    "circleksinterklaasfeest laravel-toolbar ai-cli-proxy device-catalog sharesafe beast agent mini nick"
).split()

# Where the running Orbit keeps container Instances on Beast.
OLD_INCUS_PROJECT = "orbit-instances"
OLD_POOL_ROOT = "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-"
STAGING_PROJECT = "default"
STAGING_POOL = "orbit-tasks"
INCUS_SOCKET = "/var/lib/incus/unix.socket"


# ---- plan (read only) ----

def orbit(*args):
    """One read command of the running Orbit's CLI, as JSON."""
    out = subprocess.run(["orbit", *args, "--json"], capture_output=True, text=True, timeout=120)
    if out.returncode != 0:
        raise RuntimeError(f"orbit {args[0]} failed: {out.stderr.strip()[:300]}")
    return json.loads(out.stdout)


def seed_snapshot(seed_commit, snapshots):
    """The old default's seed snapshot, `seed-<commit>`, when Incus holds it."""
    if not seed_commit:
        return None
    name = f"seed-{seed_commit}"
    return name if name in snapshots else None


def incus_snapshots(instance_id):
    out = subprocess.run(["incus", "snapshot", "list", "--project", OLD_INCUS_PROJECT, f"instance-{instance_id}",
                          "-f", "csv", "-c", "n"], capture_output=True, text=True, timeout=60)
    return set(out.stdout.split()) if out.returncode == 0 else set()


def default_decision(project, default, nodes, snapshots, export_node="beast"):
    """Whether the old default's seed is adopted, and why not when it is not. Answers (mode, reason, snapshot).

    Adopted: an active container Instance on the export node whose seed snapshot exists. Fresh: a repository Project
    with no such default. None: a generic Project, which has no Instances."""
    if project["type"] == "generic":
        return "none", "a generic Project has no Instances", None
    if default is None:
        return "fresh", "the running Orbit has no default Instance", None
    node = nodes.get(default["node_id"], str(default["node_id"]))
    if node != export_node:
        return "fresh", f"the default runs on {node}, not on {export_node}", None
    path = default.get("checkout_path") or ""
    if not path.startswith(f"{OLD_POOL_ROOT}{default['id']}/"):
        return "fresh", "the default is a host checkout, not a container", None
    if default["status"] != "active":
        return "fresh", f"the default is {default['status']}", None
    snapshot = seed_snapshot(default.get("seed_commit"), snapshots)
    if snapshot is None:
        return "fresh", "the default has no seed snapshot", None
    return "adopt", None, snapshot


def plan_project(p, instances, routes, nodes, steps, deploy_steps, processes, snapshots_of):
    default = next((i for i in instances if i["project_id"] == p["id"] and i["name"] == "default"), None)
    mode, reason, snapshot = default_decision(p, default, nodes, snapshots_of(default["id"]) if default else set())
    own = [r for r in routes if r["project_id"] == p["id"]]
    to_default = [r for r in own if default and any(t["instance_id"] == default["id"] for t in r["targets"])]
    plain = [r for r in to_default if not r.get("web_root") and not r.get("upstream") and r["publication"] == "private"]
    gaps = []
    for r in to_default:
        if r not in plain:
            gaps.append(f"route {r['domain']}: web root {r.get('web_root')!r}, upstream {r.get('upstream')!r} or a "
                        "public publication has no Omega form on an Instance Route; left out")
    for r in own:
        if r not in to_default:
            target = ", ".join(str(t["instance_id"]) for t in r["targets"])
            gaps.append(f"route {r['domain']}: serves Instance {target}, which is not the default; feature and "
                        "production Instances do not move")
    for d in processes:
        if "development" in d["environments"] and d["spec"].get("runtime") != "systemd":
            gaps.append(f"process {d['name']}: runtime {d['spec'].get('runtime')} cannot run in an Instance container")
    if p["type"] != "generic" and default is None:
        gaps.append("no default Instance in the running Orbit: the default is created fresh")
    body = {"slug": p["slug"], "name": p["name"], "type": p["type"]}
    if p["type"] == "generic":
        body["node"] = nodes.get(p.get("node_id"))
    else:
        body.update({"repository_url": p["repository_url"], "source_access": p["source_access"],
                     "default_branch": p["default_branch"], "root": p["root"]})
    return {
        "slug": p["slug"],
        "project": body,
        "setup_steps": [{k: s[k] for k in ("name", "command", "timeout_seconds") if k in s} for s in steps],
        "dev_deploy_steps": [{k: s[k] for k in ("name", "command", "timeout_seconds", "required", "inputs") if k in s}
                             for s in deploy_steps],
        "processes": [{"name": d["name"], "environments": d["environments"], "spec": d["spec"]} for d in processes],
        "default": {
            "mode": mode,
            "reason": reason,
            "old_instance_id": default["id"] if default else None,
            "snapshot": snapshot,
            "seed_commit": default.get("seed_commit") if default else None,
            "domains": [r["domain"] for r in plain],
        },
        "gaps": gaps,
    }


def cmd_plan(a):
    projects = {p["slug"]: p for p in orbit("project:list")["projects"]}
    instances = orbit("instance:list")["instances"]
    routes = orbit("route:list")["routes"]
    node_list = orbit("node:list")
    nodes = {n["id"]: n["name"] for n in (node_list.get("nodes", node_list) if isinstance(node_list, dict) else node_list)}
    plans, missing = [], []
    for slug in (a.only or PROJECTS):
        p = projects.get(slug)
        if p is None:
            missing.append(slug)
            continue
        steps = orbit("instance:setup-step:list", f"--project={p['id']}")["steps"]
        deploy_steps = orbit("project:dev-deploy-step:list", f"--project={p['id']}")["steps"]
        defs = []
        for d in orbit("process:list", f"--project={p['id']}")["definitions"]:
            shown = orbit("process:show", f"--project={p['id']}", d["name"])
            defs.append({"name": shown["name"], "environments": shown["environments"], "spec": shown["spec"]})
        plans.append(plan_project(p, instances, routes, nodes, steps, deploy_steps, defs, incus_snapshots))
    out = {"read_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "projects": plans, "missing": missing}
    fd = os.open(a.out, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(out, f, indent=1)
    adopt = sum(1 for p in plans if p["default"]["mode"] == "adopt")
    print(f"plan: {len(plans)} Projects, {adopt} seeds to adopt, missing {missing or 'none'} -> {a.out}")


# ---- export (Beast host; reads the old seed snapshot only) ----

class Incus:
    """The local Incus API over its unix socket (the `incus-admin` group)."""

    def request(self, method, path, body=None):
        conn = http.client.HTTPConnection("incus")
        conn.sock = socket.socket(socket.AF_UNIX)
        conn.sock.connect(INCUS_SOCKET)
        conn.request(method, path, body=None if body is None else json.dumps(body),
                     headers={"Content-Type": "application/json"} if body is not None else {})
        r = conn.getresponse()
        data = r.read()
        return r.status, r.getheader("X-Incus-Type"), data

    def files(self, name, path):
        q = urllib.parse.urlencode({"project": STAGING_PROJECT, "path": path})
        return self.request("GET", f"/1.0/instances/{name}/files?{q}")

    def delete(self, name, path):
        q = urllib.parse.urlencode({"project": STAGING_PROJECT, "path": path})
        status, _, data = self.request("DELETE", f"/1.0/instances/{name}/files?{q}")
        if status != 200:
            raise RuntimeError(f"delete {path}: {status} {data[:200]!r}")


def old_units(entries, kind_of):
    """The unit files the old Orbit wrote: every regular file directly in /etc/systemd/system. The image's own entries
    there are links and folders. Answers the files and the drop-in folders that belong to them."""
    units = sorted(e for e in entries if kind_of(e) == "file")
    dropins = sorted(e for e in entries if kind_of(e) == "directory" and e.endswith(".d") and e[:-2] in units)
    return units, dropins


def strip_old_units(incus, name):
    base = "/etc/systemd/system"
    status, _, data = incus.files(name, base)
    if status != 200:
        raise RuntimeError(f"list {base}: {status}")
    entries = json.loads(data)["metadata"]
    kinds = {e: incus.files(name, f"{base}/{e}")[1] for e in entries}
    units, dropins = old_units(entries, kinds.get)
    for d in dropins:
        for f in json.loads(incus.files(name, f"{base}/{d}")[2])["metadata"]:
            incus.delete(name, f"{base}/{d}/{f}")
        incus.delete(name, f"{base}/{d}")
    for e in entries:
        if kinds[e] == "directory" and e.endswith(".wants"):
            for link in json.loads(incus.files(name, f"{base}/{e}")[2])["metadata"]:
                if link in units:
                    incus.delete(name, f"{base}/{e}/{link}")
    for u in units:
        incus.delete(name, f"{base}/{u}")
    return units


def run(*argv, timeout=3600):
    out = subprocess.run(list(argv), capture_output=True, text=True, timeout=timeout)
    if out.returncode != 0:
        raise RuntimeError(f"{argv[0]} {argv[1]} failed: {out.stderr.strip()[-300:]}")
    return out.stdout


def export_one(p, archives):
    d = p["default"]
    staging = f"omega-import-{d['old_instance_id']}"
    path = os.path.join(archives, f"{p['slug']}.tar.zst")
    subprocess.run(["incus", "delete", "-f", "--project", STAGING_PROJECT, staging], capture_output=True)
    t = time.monotonic()
    try:
        # A copy of the existing snapshot into another pool: a full send, no new snapshot, nothing on the old Instance.
        run("incus", "copy", f"instance-{d['old_instance_id']}/{d['snapshot']}", staging,
            "--project", OLD_INCUS_PROJECT, "--target-project", STAGING_PROJECT, "--storage", STAGING_POOL,
            "--no-profiles")
        devices = json.loads(run("incus", "query", f"/1.0/instances/{staging}?project={STAGING_PROJECT}"))["devices"]
        for dev in devices:
            if dev != "root":
                run("incus", "config", "device", "remove", "--project", STAGING_PROJECT, staging, dev)
        units = strip_old_units(Incus(), staging)
        if os.path.exists(path):
            os.remove(path)
        run("incus", "export", "--project", STAGING_PROJECT, "--instance-only", "--compression", "zstd",
            staging, path)
    finally:
        subprocess.run(["incus", "delete", "-f", "--project", STAGING_PROJECT, staging], capture_output=True)
    size = os.path.getsize(path)
    print(f"export {p['slug']}: instance-{d['old_instance_id']}/{d['snapshot']} -> {path} "
          f"({size / 1e6:.0f} MB, {time.monotonic() - t:.0f}s; removed units {', '.join(units) or 'none'})")


def cmd_export(a):
    with open(a.plan) as f:
        plan = json.load(f)
    os.makedirs(a.archives, mode=0o700, exist_ok=True)
    for p in plan["projects"]:
        if a.only and p["slug"] not in a.only:
            continue
        if p["default"]["mode"] == "adopt":
            export_one(p, a.archives)


# ---- apply (the Omega Gateway) ----

class Omega:
    def __init__(self, api, token):
        self.api = api.rstrip("/")
        self.token = token
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def call(self, method, path, body=None, raw=None, timeout=60):
        headers = {"Authorization": "Bearer " + self.token}
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        if raw is not None:
            data = raw
            headers["Content-Type"] = "application/octet-stream"
            headers["Content-Length"] = str(os.fstat(raw.fileno()).st_size)
        req = urllib.request.Request(self.api + path, method=method, data=data, headers=headers)
        try:
            with self.opener.open(req, timeout=timeout) as r:
                text = r.read()
                return r.status, json.loads(text) if text else {}
        except urllib.error.HTTPError as e:
            text = e.read()
            try:
                return e.code, json.loads(text)
            except ValueError:
                return e.code, {"error": {"code": f"http.{e.code}", "message": text[:200].decode(errors="replace")}}

    def need(self, method, path, body=None, ok=(200, 201), **kw):
        status, res = self.call(method, path, body, **kw)
        if status not in ok:
            raise ApplyError(f"{method} {path}: {status} {res.get('error', res)}")
        return res

    def follow(self, op, what, bound=3600):
        t0 = time.monotonic()
        while time.monotonic() - t0 < bound:
            d = self.need("GET", f"/operations/{op['id']}")["data"]
            if d["status"] not in ("running", "pending"):
                if d["status"] != "succeeded":
                    raise ApplyError(f"{what}: {d['kind']} {d['status']}: {d.get('error')}")
                return d
            time.sleep(3)
        raise ApplyError(f"{what}: still running after {bound}s")

    def exists(self, path):
        return self.call("GET", path)[0] == 200


class ApplyError(Exception):
    pass


def map_domain(domain, suffix):
    """An old private domain on Omega's suffix: its last label goes (`dlf.test` -> `dlf.<suffix>`)."""
    head, _, _ = domain.rpartition(".")
    return f"{head}.{suffix}" if head else None


def items(res):
    d = res.get("data", res)
    return d if isinstance(d, list) else d.get("items", d.get("steps", []))


def describe(p, suffix, node):
    d = p["default"]
    domain = map_domain(d["domains"][0], suffix) if d["domains"] else None
    parts = [f"create {p['project']['type']} Project", f"{len(p['setup_steps'])} setup steps",
             f"{len(p['dev_deploy_steps'])} dev deploy steps", f"{len(p['processes'])} Project processes"]
    if d["mode"] == "adopt":
        parts.append(f"default on {node} ADOPTED from instance-{d['old_instance_id']}/{d['snapshot']}")
    elif d["mode"] == "fresh":
        parts.append(f"default on {node} FRESH ({d['reason']})")
    else:
        parts.append(f"no Instance ({d['reason']})")
    if domain:
        parts.append(f"Route {domain}")
    return "; ".join(parts)


def apply_project(o, p, a):
    slug = p["slug"]
    body = dict(p["project"])
    if body.get("node") and not o.exists(f"/nodes/{body['node']}"):
        note = f"node {body['node']} is not an Omega node yet: the generic Project is created without it"
        body.pop("node")
        p["gaps"].append(note)
    if body.get("node") is None:
        body.pop("node", None)
    if a.dry_run:
        state = "exists" if o.exists(f"/projects/{slug}") else "new"
        print(f"[dry] {slug} ({state}): {describe(p, a.domain_suffix, a.node)}")
        for g in p["gaps"]:
            print(f"[dry]   gap: {g}")
        return
    o.need("POST", "/projects", body)
    for kind, steps in (("setup-steps", p["setup_steps"]), ("dev-deploy-steps", p["dev_deploy_steps"])):
        have = {s["name"] for s in items(o.need("GET", f"/projects/{slug}/{kind}"))}
        for s in steps:
            if s["name"] not in have:
                o.need("POST", f"/projects/{slug}/{kind}", s)
    have = {d["name"] for d in items(o.need("GET", f"/projects/{slug}/processes"))}
    for d in p["processes"]:
        if d["name"] not in have:
            o.need("POST", f"/projects/{slug}/processes", d)
    d = p["default"]
    if d["mode"] == "none" or a.records_only:
        print(f"{slug}: Project, steps and processes recorded")
        return
    listed = items(o.need("GET", f"/instances?project={slug}"))
    if any(i["name"] == "default" for i in listed):
        print(f"{slug}: default exists; nothing more to do")
        return
    create = {"project": slug, "node": a.node, "name": "default"}
    if d["domains"]:
        create["domain"] = map_domain(d["domains"][0], a.domain_suffix)
    t = time.monotonic()
    if d["mode"] == "adopt":
        path = os.path.join(a.archives, f"{slug}.tar.zst")
        with open(path, "rb") as f:
            archive = o.need("POST", "/seed-archives", raw=f, ok=(201,), timeout=3600)["data"]
        create["seed_archive"] = archive
    op = o.need("POST", "/instances", create, ok=(202,))["data"]
    done = o.follow(op, f"{slug} default")
    print(f"{slug}: default {d['mode']} on {a.node} in {time.monotonic() - t:.0f}s, "
          f"container {done['result'].get('container')}, seed {done['result'].get('seed')}")


def cmd_apply(a):
    with open(a.plan) as f:
        plan = json.load(f)
    with open(a.token_file) as f:
        token = f.read().strip()
    o = Omega(a.api, token)
    failed = []
    for p in plan["projects"]:
        if a.only and p["slug"] not in a.only:
            continue
        try:
            apply_project(o, p, a)
        except ApplyError as e:
            failed.append(p["slug"])
            print(f"{p['slug']}: FAILED: {e}")
    if plan.get("missing"):
        print(f"missing in the running Orbit: {', '.join(plan['missing'])}")
    print(f"{'dry run' if a.dry_run else 'apply'}: {len(plan['projects'])} Projects, failed: {failed or 'none'}")
    return 1 if failed else 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    pl = sub.add_parser("plan")
    pl.add_argument("--out", default="plan.json")
    pl.add_argument("--only", type=lambda s: s.split(","))
    ex = sub.add_parser("export")
    ex.add_argument("--plan", default="plan.json")
    ex.add_argument("--archives", required=True)
    ex.add_argument("--only", type=lambda s: s.split(","))
    ap_ = sub.add_parser("apply")
    ap_.add_argument("--plan", default="plan.json")
    ap_.add_argument("--api", required=True, help="the Omega Gateway's /api/v1 URL")
    ap_.add_argument("--token-file", required=True)
    ap_.add_argument("--node", required=True, help="the Omega app-dev node for the defaults")
    ap_.add_argument("--domain-suffix", required=True)
    ap_.add_argument("--archives", default="archives")
    ap_.add_argument("--only", type=lambda s: s.split(","))
    ap_.add_argument("--dry-run", action="store_true")
    ap_.add_argument("--records-only", action="store_true", help="Projects, steps and processes; no Instance")
    a = ap.parse_args(argv)
    return {"plan": cmd_plan, "export": cmd_export, "apply": cmd_apply}[a.cmd](a) or 0


if __name__ == "__main__":
    sys.exit(main())
