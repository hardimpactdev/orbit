"""Run the orbit-nats integration test against nats-server 2.15.2, through an upgrade from and a rollback to the
previous Gateway.

    run.py [NATS_SERVER] [--previous REF]

NATS_SERVER defaults to the Gateway's installed binary, /usr/local/bin/nats-server. REF defaults to 3c2770a9d8, the last
commit before orbit-nats, whose nats.conf serves only `relay.*`; the run refuses a REF whose nats.conf serves `nats.*`
or lacks `relay.*`. That release runs from a temporary Git worktree that borrows this checkout's Composer packages.

One JetStream store and the records of step 2 last through every step. Each worker stays up while nats-server restarts
under it, as on the Gateway host:

1. The previous nats.conf rejects a Gateway that signs with the issuer from before WebSockets.
2. The candidate Gateway's worker starts against the previous nats.conf (the Gateway deploys first) and publishes.
3. nats-server restarts onto the candidate nats.conf under that worker. conn-server 0.6.6's first open and pull
   succeed, then every client, permission and route check runs.
4. nats-server rolls back onto the previous nats.conf under the same worker. The first open and pull succeed.
5. The previous Gateway's worker starts against the candidate nats.conf: the Gateway rolls back first.
6. nats-server rolls back onto the previous nats.conf under that worker. Its first open answers `{}` and the next
   reconnects, or, once its 10 idle seconds have passed, it opens at once: the previous release's behaviour after a
   restart. Steps 3 and 4 require the candidate's first open to succeed.
"""
import argparse
import base64
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, closing
from pathlib import Path

live = Path(__file__).resolve().parent
agent = live.parents[3]
repo = agent.parents[1]
gateway_root = agent.parent / "gateway"
arguments = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
arguments.add_argument("server", nargs="?", default="/usr/local/bin/nats-server")
arguments.add_argument("--previous", default="3c2770a9d8422540e6dfd48c8af2491ee4e4cd96")
options = arguments.parse_args()
server = Path(options.server).resolve()
if subprocess.check_output([server, "-v"], text=True).strip() != "nats-server: v2.15.2":
    sys.exit("This test requires nats-server 2.15.2")


def port(taken=()):
    while True:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            chosen = str(sock.getsockname()[1])
        if chosen not in taken:
            return chosen


def stop(process):
    process.terminate()
    process.wait(timeout=10)


with tempfile.TemporaryDirectory() as temp, ExitStack() as cleanup:
    work = Path(temp)
    raw = port()
    ws = port({raw})
    monitor = port({raw, ws})
    database = work / "gateway.sqlite"
    database.touch()
    env = dict(os.environ, DB_DATABASE=str(database), APP_ENV="testing", ORBIT_HOME=temp,
               APP_KEY="base64:" + base64.b64encode(os.urandom(32)).decode(), QUEUE_CONNECTION="sync",
               ORBIT_NATS_WS_CERT=str(work / "cert.pem"), ORBIT_NATS_WS_KEY=str(work / "server.key"),
               ORBIT_NATS_PORT=raw, ORBIT_NATS_WS_PORT=ws, ORBIT_CONN_MANAGED_TARGETS="true", NATS_TEST_DIR=temp)

    def run(*cmd, **extra):
        subprocess.run(cmd, check=True, env=dict(env, **extra), cwd=work)

    def openssl(*cmd):
        subprocess.run(["openssl", *cmd], check=True, cwd=work, stderr=subprocess.DEVNULL)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=Orbit NATS test CA",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", "server.key", "-out", "server.csr")
    (work / "extensions").write_text("subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
            "-days", "1", "-out", "cert.pem", "-extfile", "extensions")

    # The previous release, with its own Composer class map over this checkout's packages: its classes load from its tree.
    previous = work / "previous"
    subprocess.run(["git", "worktree", "add", "--quiet", "--detach", previous, options.previous], check=True, cwd=repo)
    cleanup.callback(subprocess.run, ["git", "worktree", "remove", "--force", previous], cwd=repo)
    previous_root = previous / "apps/gateway"
    (previous_root / "vendor").mkdir()
    for entry in (gateway_root / "vendor").iterdir():
        target = previous_root / "vendor" / entry.name
        if entry.name in ("composer", "autoload.php"):
            (shutil.copytree if entry.is_dir() else shutil.copy2)(entry, target)
        else:
            target.symlink_to(entry)

    gateway = ["php", live / "gateway.php"]
    run(*gateway, "prepare")
    run(*gateway, "config", "previous.conf", ORBIT_GATEWAY_ROOT=str(previous_root))
    configs = {}
    for name in ("previous", "candidate"):
        conf = work / f"{name}.conf"
        with conf.open("a") as file:
            file.write(f'http: "127.0.0.1:{monitor}"\n')
        run(server, "-t", "-c", conf)
        configs[name] = conf.read_text()
    # The invariant behind a lossless upgrade and rollback: one store, the same accounts and the same Gateway users.
    for pattern in (r"^jetstream \{.*$", r"^  ORBIT \{.*$", r"^  RELAY \{ jetstream: enabled, users: \[[^\]]*\]",
                    r"^  RELAY_CLIENTS \{ jetstream: disabled", r"^authorization \{.*$"):
        found = [re.search(pattern, conf, re.M) for conf in configs.values()]
        assert all(found) and found[0].group(0) == found[1].group(0), pattern
    # A previous release from after the rename would turn the upgrade into the candidate against itself.
    if '"relay.open.>"' not in configs["previous"] or '"nats.open.>"' in configs["previous"]:
        sys.exit(f"--previous {options.previous} is not a release before orbit-nats: its nats.conf must serve "
                 "relay.open.> and not nats.open.>")

    notice = cleanup.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
    notice.bind(str(work / "notify"))
    env["NOTIFY_SOCKET"] = str(work / "notify")
    env["ORBIT_NATS_SEED"] = (work / "seed").read_text()
    broker = None

    def start_broker(name):
        global broker
        if broker is not None:
            stop(broker)
        broker = subprocess.Popen([server, "-c", work / f"{name}.conf"], cwd=work)
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", int(raw)), timeout=0.1):
                    return
            except ConnectionRefusedError:
                time.sleep(0.05)
        sys.exit(f"nats-server did not start on {name}.conf")

    cleanup.callback(lambda: broker is not None and stop(broker))

    def start_worker(stack, root=gateway_root, **extra):
        worker = subprocess.Popen(["php", root / "artisan", "orbit:engine-consume"],
                                  env=dict(env, **extra), cwd=work, start_new_session=True)
        stack.callback(worker.wait, timeout=10)
        stack.callback(os.killpg, worker.pid, signal.SIGTERM)
        notice.settimeout(15)
        while b"READY=1" not in notice.recv(4096):
            pass
        if b"BARRIER=1" not in notice.recv(4096):
            sys.exit("Unexpected readiness barrier")

    def subscribed(account):
        with closing(http.client.HTTPConnection("127.0.0.1", int(monitor), timeout=3)) as http_monitor:
            http_monitor.request("GET", f"/subsz?subs=1&acc={account}")
            return {sub["subject"] for sub in json.load(http_monitor.getresponse()).get("subscriptions_list") or []}

    def serving(prefixes):
        """Waits until the worker answers the auth callout and its provisioner subscribes in RELAY, after a start or once its
        sockets reconnect after a broker restart. The worker's readiness does not cover the provisioner."""
        for _ in range(150):
            if ("$SYS.REQ.USER.AUTH" in subscribed("ORBIT")
                    and {f"{prefix}.open.>" for prefix in prefixes} <= subscribed("RELAY")):
                return
            time.sleep(0.1)
        sys.exit(f"The worker did not subscribe to the auth callout and {prefixes}")

    def cargo_test(*names):
        subprocess.run(["cargo", "test", "-p", "orbit-nats", "--features", "ws", "--test", "live_nats", "--",
                        "--ignored", "--exact", "--nocapture", *names], env=env, cwd=agent, check=True, timeout=180)

    def phase(title):
        print(f"\n== {title}", flush=True)

    phase("1. The previous nats.conf rejects the issuer from before WebSockets")
    start_broker("previous")
    with ExitStack() as worker:
        start_worker(worker, ORBIT_NATS_WS_CERT="", ORBIT_NATS_WS_KEY="")
        cargo_test("rollback_rejects_legacy_issuer")

    candidate_worker = cleanup.enter_context(ExitStack())
    phase("2. Upgrade: the candidate Gateway's worker against the previous nats.conf")
    start_worker(candidate_worker)
    serving(["nats", "relay"])
    run(*gateway, "publish")
    # This also opens the worker's cached request socket, which the next restart closes.
    cargo_test("legacy_replay")

    phase("3. Upgrade: nats-server restarts onto the candidate nats.conf under the same worker")
    start_broker("candidate")
    serving(["nats", "relay"])
    # conn-server 0.6.6 first: its first open and pull after the restart.
    cargo_test("legacy_replay")
    cargo_test("websocket_replay", "broker_enforces_connection_and_target_permissions")
    # Inspect the broker's effective routing table, including implicitly installed services.
    with closing(http.client.HTTPConnection("127.0.0.1", int(monitor), timeout=3)) as http_monitor:
        accounts = {}
        for name in ("ORBIT", "RELAY", "RELAY_CLIENTS"):
            http_monitor.request("GET", f"/accountz?acc={name}")
            accounts[name] = json.load(http_monitor.getresponse())["account_detail"]
    clients = accounts["RELAY_CLIENTS"]
    assert not clients["jetstream_enabled"] and not clients.get("exports")
    assert not accounts["ORBIT"].get("exports")
    assert all(imp["account"] != "RELAY_CLIENTS"
               for account in accounts.values() for imp in account.get("imports", []))
    exports = {"nats.open.>": "Singleton", "relay.open.>": "Singleton"}
    for stream in ("EVENTS", "TARGET_NOTICES"):
        exports[f"$JS.API.CONSUMER.INFO.{stream}.*"] = "Singleton"
        exports[f"$JS.API.CONSUMER.MSG.NEXT.{stream}.*"] = "Streamed"
    assert {e["subject"]: e["response_type"] for e in accounts["RELAY"]["exports"]} == exports
    assert all(e["approved_accounts"] == ["RELAY_CLIENTS"] for e in accounts["RELAY"]["exports"])
    # Each JetStream consumer export is imported twice: once on `nats.*` and once on the `relay.*` alias for conn-server 0.6.6.
    routes = {(imp["subject"], imp["local_subject"]) for imp in clients["imports"] if imp["account"] == "RELAY"}
    expected = {(f"{prefix}.open.>", f"{prefix}.open.>") for prefix in ("nats", "relay")}
    for stream in ("EVENTS", "TARGET_NOTICES"):
        for operation in ("INFO", "MSG.NEXT"):
            for prefix in ("nats", "relay"):
                expected.add((f"$JS.API.CONSUMER.{operation}.{stream}.*", f"{prefix}.{operation}.{stream}.*"))
    assert routes == expected, routes
    # These destinations have neither a local stream nor any matching import in the client account.
    for prefix in ("orbit.receipts", "orbit.node", "orbit.events", "orbit.conn.target", "orbit.engine", "$KV.NODES"):
        root = prefix.split(".")[0]
        assert all(imp["local_subject"].split(".")[0] not in ("*", ">", root) for imp in clients["imports"]), prefix

    phase("4. Rollback: nats-server restarts onto the previous nats.conf under the same candidate worker")
    start_broker("previous")
    serving(["nats", "relay"])
    cargo_test("legacy_replay")
    candidate_worker.close()

    phase("5. Rollback: the previous Gateway's worker against the candidate nats.conf")
    start_broker("candidate")
    with ExitStack() as worker:
        start_worker(worker, previous_root)
        serving(["relay"])
        cargo_test("legacy_replay")

        phase("6. Rollback: nats-server restarts onto the previous nats.conf under the previous worker")
        start_broker("previous")
        serving(["relay"])
        # Either outcome of the previous release, then a full replay; steps 3 and 4 accept only the first.
        cargo_test("previous_release_first_open_after_restart")
        cargo_test("legacy_replay")

    run(*gateway, "audit")
    print("Verified the upgrade and the rollback on one store, stream sequences, both inbox witness streams and "
          "effective account routes.")
