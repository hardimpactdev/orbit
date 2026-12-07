#!/usr/bin/env python3
"""Slice 6 prod-data proof on a fan-out clone (omega-sabre-1). Runs as root inside the clone after fixture.sh.

Never prints the Gateway token or database passwords.
"""
from datetime import datetime, timedelta
import json, os, subprocess, sys, time, urllib.error, urllib.request

B = "http://10.232.2.11:8080/api/v1"
urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({})))
TOKEN = subprocess.run(
    ["incus", "exec", "gateway", "--", "sed", "-n", "s/^ORBIT_TOKEN=//p", "/etc/orbit/gateway.env"],
    capture_output=True, text=True, check=True,
).stdout.strip()

WG = "10.232.2.24"
LAN = "10.232.20.24"
APP_PROD_LAN = "10.232.20.13"


def log(msg):
    print(time.strftime("%H:%M:%S"), msg, flush=True)


def api(method, path, body=None):
    req = urllib.request.Request(
        B + path,
        method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, json.load(r)
    except urllib.error.HTTPError as e:
        return e.code, json.load(e)


def sh(node, cmd, check=True):
    r = subprocess.run(["incus", "exec", node, "--", "sh", "-c", cmd], capture_output=True, text=True)
    if check and r.returncode != 0:
        raise SystemExit(f"{node} cmd failed ({r.returncode}): {r.stderr.strip()}")
    return r.stdout.strip()


def follow(op_id, limit=300):
    t0 = time.monotonic()
    while time.monotonic() - t0 < limit:
        _, body = api("GET", f"/operations/{op_id}")
        if body["data"]["status"] != "running":
            return body["data"], time.monotonic() - t0
        time.sleep(0.5)
    raise SystemExit(f"operation {op_id} still running after {limit}s")


def run_op(method, path, body=None, expect="succeeded", limit=300):
    status, res = api(method, path, body)
    if status != 202:
        raise SystemExit(f"{method} {path} -> {status} {json.dumps(res)}")
    op, secs = follow(res["data"]["id"], limit)
    log(f"{method} {path}: {op['kind']} {op['status']} in {secs:.1f}s")
    if op["status"] != expect:
        raise SystemExit(json.dumps(op, indent=2))
    return op


def docker_state(name):
    out = sh("s6n-services", f"docker inspect --format '{{{{.State.Pid}}}}|{{{{.State.StartedAt}}}}' {name}")
    pid, started = out.split("|", 1)
    return int(pid), started


def systemd_pid(unit):
    return int(sh("s6n-services", f"systemctl show --value --property=MainPID {unit}"))


def pg_start_time():
    return sh(
        "s6n-services",
        f"PGPASSWORD=s6d-hauzer-pw-01 psql -h {LAN} -p 5434 -U hauzer -d hauzer -tAc 'SELECT pg_postmaster_start_time()::text'",
    )


def start_background_clients():
    """Starts persistent PostgreSQL client and Valkey queue producer/consumer on s6n-services over LAN."""
    pg_script = (
        "import json, os, subprocess, time\n"
        f"p = subprocess.Popen(['psql', '-h', '{LAN}', '-p', '5434', '-U', 'hauzer', '-d', 'hauzer', '-v', 'ON_ERROR_STOP=1', '-tA'], "
        "stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, "
        "env={**os.environ, 'PGPASSWORD': 's6d-hauzer-pw-01'}, text=True, bufsize=1)\n"
        "ok = 0\n"
        "errs = 0\n"
        "while not os.path.exists('/tmp/s6-clients.stop'):\n"
        "    try:\n"
        "        p.stdin.write('SELECT count(*) FROM items;\\n')\n"
        "        p.stdin.flush()\n"
        "        line = p.stdout.readline().strip()\n"
        "        if line == '2':\n"
        "            ok += 1\n"
        "        else:\n"
        "            errs += 1\n"
        "    except Exception:\n"
        "        errs += 1\n"
        "        break\n"
        "    time.sleep(0.5)\n"
        "p.stdin.close()\n"
        "p.wait(timeout=5)\n"
        "with open('/tmp/s6-pg-client.result', 'w') as f:\n"
        "    json.dump({'ok': ok, 'errors': errs, 'rc': p.returncode}, f)\n"
    )
    vk_script = (
        "import json, os, socket, time\n"
        "def cmd(s, *args):\n"
        "    buf = f'*{len(args)}\\r\\n' + ''.join(f'${len(a)}\\r\\n{a}\\r\\n' for a in args)\n"
        "    s.sendall(buf.encode())\n"
        "    return s.recv(4096).decode()\n"
        f"prod = socket.create_connection(('{LAN}', 6379), timeout=5)\n"
        f"cons = socket.create_connection(('{LAN}', 6379), timeout=5)\n"
        "assert '+OK' in cmd(prod, 'AUTH', 'hauzer-prod-valkey', 's6d-valkey-hauzer-pw')\n"
        "assert '+OK' in cmd(cons, 'AUTH', 'hauzer-prod-valkey', 's6d-valkey-hauzer-pw')\n"
        "pushed = 0\n"
        "popped = 0\n"
        "errs = 0\n"
        "while not os.path.exists('/tmp/s6-clients.stop'):\n"
        "    job = f'job-{pushed}'\n"
        "    if ':1' in cmd(prod, 'RPUSH', 'queue:s6d', job):\n"
        "        pushed += 1\n"
        "    else:\n"
        "        errs += 1\n"
        "        break\n"
        "    resp = cmd(cons, 'BLPOP', 'queue:s6d', '2')\n"
        "    if job in resp:\n"
        "        popped += 1\n"
        "    else:\n"
        "        errs += 1\n"
        "        break\n"
        "    time.sleep(0.5)\n"
        "prod.close(); cons.close()\n"
        "with open('/tmp/s6-vk-client.result', 'w') as f:\n"
        "    json.dump({'pushed': pushed, 'popped': popped, 'errors': errs}, f)\n"
    )
    sh("s6n-services", "rm -f /tmp/s6-clients.stop /tmp/s6-pg-client.result /tmp/s6-vk-client.result")
    subprocess.run(["incus", "file", "push", "-", "s6n-services/tmp/pg_client.py"], input=pg_script, text=True, check=True)
    subprocess.run(["incus", "file", "push", "-", "s6n-services/tmp/vk_client.py"], input=vk_script, text=True, check=True)
    p1 = subprocess.Popen(["incus", "exec", "s6n-services", "--", "python3", "/tmp/pg_client.py"])
    p2 = subprocess.Popen(["incus", "exec", "s6n-services", "--", "python3", "/tmp/vk_client.py"])
    return p1, p2


def stop_background_clients(p1, p2):
    sh("s6n-services", "touch /tmp/s6-clients.stop")
    p1.wait(timeout=15)
    p2.wait(timeout=15)
    pg_res = json.loads(sh("s6n-services", "cat /tmp/s6-pg-client.result"))
    vk_res = json.loads(sh("s6n-services", "cat /tmp/s6-vk-client.result"))
    return pg_res, vk_res


def main():
    # 0. Ensure s6n-services and app-prod have their LAN IPs recorded.
    for node, lan in [("s6n-services", LAN), ("app-prod", APP_PROD_LAN)]:
        st, body = api("PATCH", f"/nodes/{node}", {"lan_ip": lan})
        assert st == 200, f"PATCH /nodes/{node}: {st} {body}"
        assert body["data"]["lan_ip"] == lan
    log(f"Recorded lan_ip: s6n-services={LAN}, app-prod={APP_PROD_LAN}")

    # 1. Read-only inventory.
    st, inv = api("POST", "/nodes/s6n-services/data/inspect", {})
    assert st == 200, f"inspect failed: {st} {inv}"
    by_name = {c["name"]: c for c in inv["data"]["containers"]}
    assert by_name["orbit-process-245-services-postgres"]["private_binds_only"] is True
    assert by_name["orbit-process-162-valkey"]["private_binds_only"] is True
    assert by_name["bad-public-db"]["private_binds_only"] is False
    assert "s6d-pg-admin-pass" not in json.dumps(inv)
    log(f"Read-only inventory: {len(inv['data']['containers'])} containers, {len(inv['data']['units'])} units, {len(inv['data']['timers'])} timers")

    # 2. Prove refusal of a database container bound to 0.0.0.0.
    bad_op = run_op("POST", "/nodes/s6n-services/data/adopt", {
        "database_servers": [{
            "slug": "bad-public",
            "driver": "redis",
            "container": "bad-public-db",
            "tag": "8.1",
            "port": 15434,
            "address": WG,
            "default_open": True,
            "databases": [],
        }],
    }, expect="failed")
    assert "database.public_bind_refused" in (bad_op.get("error") or ""), bad_op
    log("Confirmed 0.0.0.0 database bind refused with database.public_bind_refused")

    # 3. Record live PIDs & start times BEFORE adoption, and start persistent clients.
    pg_pid_0, pg_started_0 = docker_state("orbit-process-245-services-postgres")
    pg_pm_0 = pg_start_time()
    vk_pid_0, vk_started_0 = docker_state("orbit-process-162-valkey")
    psh_pid_0, psh_started_0 = docker_state("orbit-process-268-powersync-hauzer")
    psm_pid_0, psm_started_0 = docker_state("orbit-process-267-powersync-mealou")
    imp_pid_0 = systemd_pid("orbit-process-301-mealou-import.service")
    py_img = sh("s6n-services", "docker inspect --format '{{index .RepoDigests 0}}' python:3.12-alpine")
    log(f"Baseline: pg={pg_pid_0}({pg_pm_0}), valkey={vk_pid_0}, ps-h={psh_pid_0}, ps-m={psm_pid_0}, import={imp_pid_0}")

    p1, p2 = start_background_clients()
    try:
        # Wait for the old minute timer to tick at least once so we have a pre-adoption tick!
        log("Waiting for first old-timer minute tick...")
        t0 = time.monotonic()
        while time.monotonic() - t0 < 75:
            ticks = sh("s6n-services", "cat /tmp/s6-minute-ticks.log").splitlines()
            if ticks:
                log(f"Observed pre-adoption tick: {ticks[-1]}")
                break
            time.sleep(1)
        else:
            raise SystemExit("Timed out waiting for pre-adoption minute tick")

        # 4. Run the in-place prod data adoption!
        manifest = {
            "database_servers": [
                {
                    "slug": "services-postgres",
                    "driver": "pgsql",
                    "container": "orbit-process-245-services-postgres",
                    "tag": "18",
                    "port": 5434,
                    "address": WG,
                    "lan_address": LAN,
                    "databases": [
                        {
                            "slug": "hauzer",
                            "database": "hauzer",
                            "locale": "C.UTF-8",
                            "username": "hauzer",
                            "password": "s6d-hauzer-pw-01",
                            "users": [
                                {"username": "ps_hauzer", "password": "s6d-ps-hauzer-pw-02", "read_only": True, "replication": True}
                            ],
                        },
                        {
                            "slug": "mealou",
                            "database": "mealou",
                            "locale": "C.UTF-8",
                            "username": "mealou",
                            "password": "s6d-mealou-pw-03",
                            "users": [
                                {"username": "ps_mealou", "password": "s6d-ps-mealou-pw-04", "read_only": True, "replication": True}
                            ],
                        },
                        {
                            "slug": "device-catalog",
                            "database": "device_catalog",
                            "locale": "C.UTF-8",
                            "username": "device_catalog",
                            "password": "s6d-devcat-pw-05",
                        },
                        {
                            "slug": "device-catalog-reader",
                            "database": "device_catalog",
                            "username": "hauzer_device_catalog_reader",
                            "password": "s6d-devcat-reader-pw-06",
                        },
                        {
                            "slug": "mealou-food-catalog",
                            "database": "mealou_food_catalog",
                            "locale": "C.UTF-8",
                            "username": "mealou_food_catalog",
                            "password": "s6d-foodcat-pw-07",
                        },
                        {
                            "slug": "powersync-storage-hauzer",
                            "database": "powersync_storage_hauzer",
                            "username": "powersync_storage_hauzer",
                            "password": "s6d-ps-store-hauzer-08",
                        },
                        {
                            "slug": "powersync-storage-mealou",
                            "database": "powersync_storage_mealou",
                            "username": "powersync_storage_mealou",
                            "password": "s6d-ps-store-mealou-09",
                        },
                    ],
                },
                {
                    "slug": "services-valkey",
                    "driver": "redis",
                    "container": "orbit-process-162-valkey",
                    "tag": "8.1",
                    "port": 6379,
                    "address": WG,
                    "lan_address": LAN,
                    "root_password": "s6d-valkey-root-pw",
                    "default_open": False,
                    "databases": [
                        {"slug": "services-valkey", "database": "0", "username": "", "password": "s6d-valkey-root-pw"},
                        {"slug": "hauzer-prod-valkey", "database": "", "username": "hauzer-prod-valkey", "password": "s6d-valkey-hauzer-pw"},
                        {"slug": "mealou-prod-valkey", "database": "", "username": "mealou-prod-valkey", "password": "s6d-valkey-mealou-pw"},
                        {"slug": "horizon-new-dawn-prod-valkey", "database": "", "username": "horizon-new-dawn-prod-valkey", "password": "s6d-valkey-horizon-pw"},
                    ],
                },
            ],
            "processes": [
                {
                    "name": "powersync-hauzer",
                    "runtime": "docker",
                    "runtime_unit": "orbit-process-268-powersync-hauzer",
                    "desired_state": "running",
                    "spec": {
                        "image": py_img,
                        "ports": [f"{WG}:8093:8080/tcp", f"{LAN}:8093:8080/tcp"],
                        "restart_policy": "unless-stopped",
                    },
                },
                {
                    "name": "powersync-mealou",
                    "runtime": "docker",
                    "runtime_unit": "orbit-process-267-powersync-mealou",
                    "desired_state": "running",
                    "spec": {
                        "image": py_img,
                        "ports": [f"{WG}:8095:8080/tcp", f"{LAN}:8095:8080/tcp"],
                        "restart_policy": "unless-stopped",
                    },
                },
                {
                    "name": "mealou-import",
                    "runtime": "systemd",
                    "runtime_unit": "orbit-process-301-mealou-import.service",
                    "desired_state": "running",
                    "spec": {"command": ["/bin/sh", "-c", "sleep 86400"]},
                },
            ],
            "schedules": [
                {
                    "name": "s6-minute-proof",
                    "calendar": "* * * * *",
                    "command": 'echo "$(date -u +%Y-%m-%dT%H:%M) omega $(date -u +%S)" >> /tmp/s6-minute-ticks.log',
                    "timeout_seconds": 50,
                    "working_directory": "/",
                    "user": "orbit",
                    "desired_timer_state": "enabled",
                    "replace_timer": "orbit-schedule-old-minute.timer",
                },
                {
                    "name": "food-import-nightly",
                    "calendar": "30 2 * * *",
                    "command": "/bin/true",
                    "timeout_seconds": 3600,
                    "working_directory": "/",
                    "user": "orbit",
                    "desired_timer_state": "enabled",
                    "replace_timer": "orbit-schedule-old-food.timer",
                },
                {
                    "name": "eprel-nightly",
                    "calendar": "0 4 * * *",
                    "command": "/bin/true",
                    "timeout_seconds": 7200,
                    "working_directory": "/",
                    "user": "orbit",
                    "desired_timer_state": "enabled",
                    "replace_timer": "orbit-schedule-old-eprel.timer",
                },
                {
                    "name": "powersync-hauzer-compact",
                    "calendar": "17 3 * * *",
                    "command": "/bin/true",
                    "timeout_seconds": 1800,
                    "working_directory": "/",
                    "user": "orbit",
                    "desired_timer_state": "enabled",
                    "replace_timer": "orbit-schedule-old-ps-compact.timer",
                },
            ],
        }

        op1 = run_op("POST", "/nodes/s6n-services/data/adopt", manifest)
        assert op1["result"]["changed"] is True
        assert len(op1["result"]["database_servers"]) == 2
        assert len(op1["result"]["databases"]) == 11
        assert len(op1["result"]["processes"]) == 3
        assert len(op1["result"]["schedules"]) == 4

        # Check passwords are encrypted in gateway SQLite and never leaked in API.
        assert "s6d-hauzer-pw-01" not in json.dumps(op1)
        raw_pw = sh(
            "gateway",
            "python3 -c \"import sqlite3; c=sqlite3.connect('/var/lib/orbit/gateway.db'); print(c.execute(\\\"SELECT password FROM database_connections WHERE slug='hauzer'\\\").fetchone()[0])\"",
        )
        assert "s6d-hauzer-pw-01" not in raw_pw and len(raw_pw) > 40, "password not encrypted!"
        log("Confirmed passwords are encrypted in Gateway SQLite and absent from API replies")

        # Verify database:tables & database:query work on adopted services-postgres:5434!
        q_op = run_op("POST", "/database-connections/hauzer/query", {"sql": "SELECT label FROM items ORDER BY id"})
        assert q_op["result"]["row_count"] == 2, q_op
        log(f"database:query on adopted hauzer: {q_op['result']['rows']}")

        # Verify process:logs works on adopted Docker & systemd Processes!
        ps_hauzer_id = op1["result"]["processes"][0]["id"]
        imp_id = op1["result"]["processes"][2]["id"]
        st, dlogs = api("GET", f"/processes/{ps_hauzer_id}/logs?lines=10")
        assert st == 200 and "powersync-hauzer-ready" in dlogs["data"]["output"], dlogs
        st, slogs = api("GET", f"/processes/{imp_id}/logs?lines=10")
        assert st == 200 and "mealou-import-started" in slogs["data"]["output"], slogs
        log("Confirmed process:logs works on adopted Docker and systemd Processes")

        # 5. Run adopt a SECOND time -> idempotent no-op (changed: false)!
        op2 = run_op("POST", "/nodes/s6n-services/data/adopt", manifest)
        assert op2["result"]["changed"] is False, json.dumps(op2["result"], indent=2)
        log("Confirmed second adopt is an idempotent no-op (changed=false)")

        # Verify ALL PIDs & start times unchanged!
        assert docker_state("orbit-process-245-services-postgres") == (pg_pid_0, pg_started_0)
        assert pg_start_time() == pg_pm_0
        assert docker_state("orbit-process-162-valkey") == (vk_pid_0, vk_started_0)
        assert docker_state("orbit-process-268-powersync-hauzer") == (psh_pid_0, psh_started_0)
        assert docker_state("orbit-process-267-powersync-mealou") == (psm_pid_0, psm_started_0)
        assert systemd_pid("orbit-process-301-mealou-import.service") == imp_pid_0
        log("Confirmed all DB start times, postmaster start time, and Process PIDs unchanged!")

        # 6. Wait for at least 2 Omega minute ticks!
        log("Waiting for 2 Omega minute ticks...")
        t0 = time.monotonic()
        while time.monotonic() - t0 < 140:
            ticks = sh("s6n-services", "cat /tmp/s6-minute-ticks.log").splitlines()
            omega_ticks = [t for t in ticks if " omega " in t]
            if len(omega_ticks) >= 2:
                log(f"Observed 2 Omega ticks: {omega_ticks}")
                break
            time.sleep(2)
        else:
            raise SystemExit("Timed out waiting for 2 Omega minute ticks")

        # 7. Test instance:node-service:attach / list / guards / detach against PowerSync!
        st, proj = api("POST", "/projects", {"slug": "s6d-hauzer-test", "name": "s6d-hauzer-test", "type": "laravel-app", "source_access": "none"})
        if st == 409:
            _, proj = api("GET", "/projects/s6d-hauzer-test")
        proj_id = proj["data"]["id"]
        inst_id = int(sh(
            "gateway",
            f"python3 -c \"import sqlite3; c=sqlite3.connect('/var/lib/orbit/gateway.db'); "
            f"c.execute(\\\"INSERT OR IGNORE INTO instances (project_id, node, name, status, kind, created_at, updated_at) VALUES ({proj_id}, 'app-prod', 'prod', 'active', 'production', '2026-12-07 00:00:00+00:00', '2026-12-07 00:00:00+00:00')\\\"); "
            f"c.commit(); print(c.execute(\\\"SELECT id FROM instances WHERE project_id={proj_id} AND name='prod'\\\").fetchone()[0])\"",
        ))
        st, att = api("POST", f"/instances/{inst_id}/node-service-targets", {
            "process_id": ps_hauzer_id,
            "port": 8093,
            "host_env_key": "POWERSYNC_HOST",
            "port_env_key": "POWERSYNC_PORT",
        })
        assert st == 200 and att["data"]["changed"] is True, f"{st} {att}"
        target_id = att["data"]["id"]
        st, dup = api("POST", f"/instances/{inst_id}/node-service-targets", {
            "process_id": ps_hauzer_id,
            "host_env_key": "POWERSYNC_HOST",
            "port_env_key": "POWERSYNC_PORT",
        })
        assert st == 200 and dup["data"]["changed"] is False and dup["data"]["reason_code"] == "instance.node_service_target_unchanged"
        st, lst = api("GET", f"/instances/{inst_id}/node-service-targets")
        assert st == 200 and len(lst["data"]) == 1
        st, se = api("POST", f"/processes/{ps_hauzer_id}/stop")
        assert st == 409 and se["error"]["code"] == "process.node_service_endpoint_in_use"
        st, de = api("DELETE", f"/processes/{ps_hauzer_id}")
        assert st == 409 and de["error"]["code"] == "process.required_by_instance_node_service"
        st, rbe = api("POST", "/nodes/s6n-services/data/rollback")
        assert st == 409 and rbe["error"]["code"] == "data.adopt_in_use"
        det_op = run_op("DELETE", f"/instances/{inst_id}/node-service-targets/{target_id}")
        assert det_op["kind"] == "instance.node_service_detach" and det_op["result"]["detached"] is True
        st, lst = api("GET", f"/instances/{inst_id}/node-service-targets")
        assert st == 200 and len(lst["data"]) == 0
        log("Confirmed instance:node-service:attach / list / guards / detach work end to end!")

        # 8. Rollback: re-enables old timers & forgets Omega records, nothing restarted!
        rb_op = run_op("POST", "/nodes/s6n-services/data/rollback")
        assert rb_op["result"]["removed_database_servers"] == 2
        assert rb_op["result"]["removed_processes"] == 3
        assert rb_op["result"]["removed_schedules"] == 4
        # Wait for 1 post-rollback old-timer tick!
        log("Waiting for 1 post-rollback old-timer minute tick...")
        before_rb_count = len(sh("s6n-services", "cat /tmp/s6-minute-ticks.log").splitlines())
        t0 = time.monotonic()
        while time.monotonic() - t0 < 75:
            ticks = sh("s6n-services", "cat /tmp/s6-minute-ticks.log").splitlines()
            if len(ticks) > before_rb_count and " old " in ticks[-1]:
                log(f"Observed post-rollback tick: {ticks[-1]}")
                break
            time.sleep(1)
        else:
            raise SystemExit("Timed out waiting for post-rollback old-timer minute tick")

    finally:
        pg_res, vk_res = stop_background_clients(p1, p2)

    # 9. Final assertions: zero client errors, zero restarts, zero missed/doubled ticks!
    log(f"Persistent PG client result: {pg_res}")
    log(f"Valkey queue client result: {vk_res}")
    assert pg_res["errors"] == 0 and pg_res["ok"] > 10, pg_res
    assert vk_res["errors"] == 0 and vk_res["pushed"] == vk_res["popped"] and vk_res["pushed"] > 10, vk_res

    assert docker_state("orbit-process-245-services-postgres") == (pg_pid_0, pg_started_0)
    assert pg_start_time() == pg_pm_0
    assert docker_state("orbit-process-162-valkey") == (vk_pid_0, vk_started_0)
    assert docker_state("orbit-process-268-powersync-hauzer") == (psh_pid_0, psh_started_0)
    assert docker_state("orbit-process-267-powersync-mealou") == (psm_pid_0, psm_started_0)
    assert systemd_pid("orbit-process-301-mealou-import.service") == imp_pid_0

    ticks = sh("s6n-services", "cat /tmp/s6-minute-ticks.log").splitlines()
    log(f"All minute ticks ({len(ticks)}):")
    for t in ticks:
        log(f"  {t}")
    minutes = [t.split()[0] for t in ticks]
    assert len(minutes) == len(set(minutes)), f"DOUBLE RUN DETECTED: {ticks}"
    dts = [datetime.strptime(m, "%Y-%m-%dT%H:%M") for m in minutes]
    for a, b in zip(dts, dts[1:]):
        assert b - a == timedelta(minutes=1), f"MISSED TICK between {a} and {b}: {ticks}"
    sources = [t.split()[1] for t in ticks]
    assert "old" in sources and "omega" in sources and sources[0] == "old" and sources[-1] == "old", sources

    log("PROOF PASSED: zero restarts, zero client errors, zero missed or doubled ticks, idempotent adopt & clean rollback!")


if __name__ == "__main__":
    main()
