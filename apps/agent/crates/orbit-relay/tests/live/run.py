"""Run the relay integration test with an installed nats-server 2.15.2 binary."""
import base64
import http.client
import json
from contextlib import ExitStack, closing
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

live = Path(__file__).resolve().parent
agent = live.parents[3]
server = Path(sys.argv[1]).resolve()
if subprocess.check_output([server, "-v"], text=True).strip() != "nats-server: v2.15.2":
    sys.exit("This test requires nats-server 2.15.2")


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return str(sock.getsockname()[1])


def stop(process):
    process.terminate()
    process.wait(timeout=10)


with tempfile.TemporaryDirectory() as temp, ExitStack() as cleanup:
    work = Path(temp)
    raw, ws = port(), port()
    while ws == raw:
        ws = port()
    database = work / "gateway.sqlite"
    database.touch()
    env = dict(os.environ, DB_DATABASE=str(database), APP_ENV="testing", ORBIT_HOME=temp,
               APP_KEY="base64:" + base64.b64encode(os.urandom(32)).decode(), QUEUE_CONNECTION="sync",
               ORBIT_NATS_WS_CERT=str(work / "cert.pem"), ORBIT_NATS_WS_KEY=str(work / "server.key"),
               ORBIT_NATS_PORT=raw, ORBIT_NATS_WS_PORT=ws, ORBIT_CONN_MANAGED_TARGETS="true", RELAY_TEST_DIR=temp)

    def run(*cmd):
        subprocess.run(cmd, check=True, env=env, cwd=work)

    def openssl(*cmd):
        subprocess.run(["openssl", *cmd], check=True, cwd=work, stderr=subprocess.DEVNULL)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=Relay test CA",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", "server.key", "-out", "server.csr")
    (work / "extensions").write_text("subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
            "-days", "1", "-out", "cert.pem", "-extfile", "extensions")
    gateway = ["php", live / "gateway.php"]
    run(*gateway, "prepare")
    monitor = port()
    while monitor in (raw, ws):
        monitor = port()
    with (work / "server.conf").open("a") as conf:
        conf.write(f'http: "127.0.0.1:{monitor}"\n')
    run(server, "-t", "-c", work / "server.conf")
    broker = subprocess.Popen([server, "-c", work / "server.conf"], cwd=work)
    cleanup.callback(stop, broker)
    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", int(raw)), timeout=0.1):
                break
        except ConnectionRefusedError:
            time.sleep(0.05)
    notice = cleanup.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
    notice.bind(str(work / "notify"))
    env["NOTIFY_SOCKET"] = str(work / "notify")
    env["ORBIT_NATS_SEED"] = (work / "seed").read_text()
    def start_worker(stack, worker_env):
        worker = subprocess.Popen(["php", agent.parent / "gateway/artisan", "orbit:engine-consume"],
                                  env=worker_env, cwd=work, start_new_session=True)
        stack.callback(worker.wait, timeout=10)
        stack.callback(os.killpg, worker.pid, signal.SIGTERM)
        notice.settimeout(15)
        while b"READY=1" not in notice.recv(4096):
            pass
        if b"BARRIER=1" not in notice.recv(4096):
            sys.exit("Unexpected readiness barrier")

    test = ["cargo", "test", "-p", "orbit-relay", "--features", "ws", "--test", "live_relay", "--"]
    # Leave the WSS-enabled broker running through a Gateway signer rollback.
    with ExitStack() as rollback:
        start_worker(rollback, dict(env, ORBIT_NATS_WS_CERT="", ORBIT_NATS_WS_KEY=""))
        subprocess.run([*test, "--ignored", "rollback_rejects_legacy_issuer"], env=env, cwd=agent, check=True, timeout=180)
    start_worker(cleanup, env)
    run(*gateway, "publish")
    subprocess.run(["cargo", "test", "-p", "orbit-relay", "--features", "ws", "--test", "live_relay",
                    "--", "--ignored", "--skip", "rollback_rejects_legacy_issuer", "--nocapture"], env=env, cwd=agent, check=True, timeout=180)
    run(*gateway, "audit")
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
    exports = {"relay.open.>": "Singleton"}
    for stream in ("EVENTS", "TARGET_NOTICES"):
        exports[f"$JS.API.CONSUMER.INFO.{stream}.*"] = "Singleton"
        exports[f"$JS.API.CONSUMER.MSG.NEXT.{stream}.*"] = "Streamed"
    assert {e["subject"]: e["response_type"] for e in accounts["RELAY"]["exports"]} == exports
    assert all(e["approved_accounts"] == ["RELAY_CLIENTS"] for e in accounts["RELAY"]["exports"])
    # These destinations have neither a local stream nor any matching import in the client account.
    for prefix in ("orbit.receipts", "orbit.node", "orbit.events", "orbit.conn.target", "orbit.engine", "$KV.NODES"):
        root = prefix.split(".")[0]
        assert all(imp["local_subject"].split(".")[0] not in ("*", ">", root) for imp in clients["imports"]), prefix
    print("Verified stream sequences, both inbox witness streams and effective account routes.")
