#!/usr/bin/env python3
"""Verify Desktop late-connect device caching in a real macOS GPUI window.

Launches the automation-enabled `conn-app` binary with NO startup server (no `CONN_GPUI_SERVER`,
no `server.json`, and `orbit-sessions.json` with `active_server_id: null`), then connects through
`connect-saved-primary` (`connect_orbit_target` -> `connect_to_server_config` -> `reset` ->
`start_engine`) and proves:
1. Unvisited thread background-syncs into `threads.sqlite3`.
2. Restarting with no startup server while the server is stopped displays cached local messages
   from SQLite before the server starts, then reconciles cleanly once the server returns.
3. Switching to a second disposable server with the same thread ID keeps both environments
   isolated in `threads.sqlite3` and UI.

All server, app, and SQLite state lives in a private temporary directory.
"""
import argparse
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e import AutomationClient  # noqa: E402


def until(check, description, timeout=45):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.1)
    raise RuntimeError(f"Timed out waiting for {description}")


@contextmanager
def running(args, env, directory, log):
    with (directory / log).open("a") as output:
        proc = subprocess.Popen(args, cwd=directory, env=env, stdout=output, stderr=output)
        try:
            yield proc
        finally:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


@contextmanager
def gui_lock():
    lock = Path("/tmp/vm-gui.lock")
    while True:
        try:
            lock.mkdir()
            break
        except FileExistsError:
            time.sleep(10)
    try:
        yield
    finally:
        lock.rmdir()


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return str(sock.getsockname()[1])


def seed_server(directory, name, env, server_bin, marker):
    stage = directory / f"fixture-{name}"
    state = directory / f"state-{name}"
    port = free_port()
    url = f"http://127.0.0.1:{port}/"
    cmd = [
        str(server_bin), "serve", "--host", "127.0.0.1", "--port", port,
        "--state-dir", str(state), "--sdk-host", "/usr/bin/false", "--no-browser",
    ]
    subprocess.run(
        [sys.executable, str(Path(__file__).with_name("seed-parity.py")), "--dev-dir", str(stage)],
        check=True,
        env=env,
    )
    engine = state / "engine.sqlite"
    with running(cmd, env, directory, f"server-{name}.log"):
        def ready():
            if not engine.exists():
                return False
            with sqlite3.connect(engine) as db:
                return db.execute("SELECT 1 FROM sqlite_master WHERE name='entities'").fetchone()
        until(ready, f"server {name} schema")
    with sqlite3.connect(engine) as db:
        db.execute("ATTACH ? AS seed", (str(stage / "userdata" / "engine.sqlite"),))
        for table in ("projects", "threads", "entities", "turn_item_positions", "meta"):
            columns = [c[1] for c in db.execute(f"PRAGMA seed.table_info({table})")]
            fields = ", ".join(columns)
            db.execute(
                f"INSERT OR REPLACE INTO main.{table} ({fields}) SELECT {fields} FROM seed.{table}"
            )
        # Stamp the pinned thread's assistant turn item with an environment-specific marker.
        pinned = "thread-parity-pinned"
        row = db.execute(
            "SELECT body FROM entities WHERE thread_id=? AND kind='turnItems' AND id=?",
            (pinned, f"ti-{pinned}-a1"),
        ).fetchone()
        assert row is not None, f"missing seeded pinned turnItem in {name}"
        body = json.loads(row[0])
        body["text"] = marker
        db.execute(
            "UPDATE entities SET body=? WHERE thread_id=? AND kind='turnItems' AND id=?",
            (json.dumps(body), pinned, f"ti-{pinned}-a1"),
        )
    token = subprocess.check_output(
        [str(server_bin), "auth", "session", "issue", "--state-dir", str(state), "--token-only"],
        env=env,
        text=True,
    ).strip()
    return {"url": url, "cmd": cmd, "state": state, "token": token, "marker": marker}


def wait_for_dump(client, condition, description):
    def check():
        data = client.call({"cmd": "dump"})
        return data if condition(data) else None
    return until(check, description)


def write_orbit_sessions(config_dir, entries):
    config_dir.mkdir(parents=True, exist_ok=True)
    path = config_dir / "orbit-sessions.json"
    payload = {
        "active_server_id": None,
        "sessions": {
            env_id: {
                "server_id": env_id,
                "url": info["url"],
                "label": env_id,
                "bearer": info["token"],
                "paired_at_unix": 1700000000,
            }
            for env_id, info in entries.items()
        },
    }
    path.write_text(json.dumps(payload, indent=2))
    os.chmod(path, 0o600)


def prove(app, server_bin, directory):
    home = directory / "home"
    home.mkdir()
    config = directory / "config"
    automation = directory / "automation-port"
    base_env = {
        k: v for k, v in os.environ.items()
        if not k.startswith("CONN_GPUI_")
    }
    base_env.update(
        HOME=str(home),
        CONN_GPUI_CONFIG_DIR=str(config),
        CONN_GPUI_ORBIT_SYNC="0",
        CONN_GPUI_AUTOMATION=str(automation),
        CONN_GPUI_DISABLE_CONTROL_SOCKET="1",
    )

    primary = seed_server(directory, "primary", base_env, server_bin, "PRIMARY-ENV-MARKER")
    second = seed_server(directory, "second", base_env, server_bin, "SECOND-ENV-MARKER")
    write_orbit_sessions(config, {"env-primary": primary, "env-second": second})
    assert not (config / "server.json").exists(), "must start without server.json"

    def start_app(stack):
        stack.enter_context(gui_lock())
        automation.unlink(missing_ok=True)
        proc = stack.enter_context(running([str(app)], base_env, directory, "gpui.log"))
        def listening():
            if proc.poll() is not None:
                raise RuntimeError(f"GPUI exited with {proc.returncode}. See {directory / 'gpui.log'}")
            return automation.exists() and automation.read_text().strip()
        until(listening, "GPUI automation")
        client = AutomationClient(int(automation.read_text()))
        stack.callback(client.close)
        return client

    pinned = "thread-parity-pinned"
    database = config / "threads.sqlite3"

    def cached_text(env_url):
        if not database.is_file():
            return None
        with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
            tables = {r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if not {"rows", "shells"} <= tables:
                return None
            row = db.execute(
                "SELECT body FROM rows WHERE env=? AND thread=? AND kind='turnItems' AND id=?",
                (env_url, pinned, f"ti-{pinned}-a1"),
            ).fetchone()
            return json.loads(row[0])["text"] if row else None

    # Phase 1: Start with NO startup server, late-connect primary, verify background sync of unvisited thread.
    with ExitStack() as phase1:
        phase1.enter_context(running(primary["cmd"], base_env, directory, "server-primary.log"))
        client = start_app(phase1)
        initial = client.call({"cmd": "dump"})
        assert initial["live"] is False, f"expected no startup connection, got {initial}"
        assert initial["sync"] == {}, f"expected no engines before connect, got {initial['sync']}"

        client.call({"cmd": "connect-saved-primary", "id": "env-primary"})
        connected = wait_for_dump(
            client,
            lambda d: d["live"] and d["timeline"] and d["timeline"]["synchronized"],
            "late primary connect and initial thread sync",
        )
        assert connected["selected"] != pinned, "pinned thread must stay unvisited during background sync"
        assert primary["url"] in connected["sync"], f"primary engine missing from sync: {connected['sync']}"
        until(
            lambda: cached_text(primary["url"]) == primary["marker"],
            "background sync of unvisited pinned thread into threads.sqlite3",
        )
        print("Phase 1 OK: late primary connect activated engine and background-synced unvisited thread.")

    # Phase 2: Offline restart (still NO startup server), late-connect primary while server is down,
    # verify local message renders before network, then start server and verify clean reconciliation.
    with ExitStack() as phase2:
        client = start_app(phase2)
        assert client.call({"cmd": "dump"})["live"] is False
        client.call({"cmd": "connect-saved-primary", "id": "env-primary"})
        wait_for_dump(
            client,
            lambda d: any(t["id"] == pinned for t in d["threads"]),
            "saved shell drawn before server starts",
        )
        client.call({"cmd": "select", "id": pinned})
        offline_view = wait_for_dump(
            client,
            lambda d: (
                d["selected"] == pinned
                and d["timeline"]
                and not d["timeline"]["synchronized"]
                and primary["marker"] in d["messages"]
            ),
            "cached local message displayed before network response",
        )
        assert offline_view["messages"].count(primary["marker"]) == 1

        phase2.enter_context(running(primary["cmd"], base_env, directory, "server-primary.log"))
        online_view = wait_for_dump(
            client,
            lambda d: (
                d["selected"] == pinned
                and d["timeline"]
                and d["timeline"]["synchronized"]
                and primary["marker"] in d["messages"]
            ),
            "reconciled synchronized thread after server starts",
        )
        assert online_view["messages"].count(primary["marker"]) == 1, "marker must appear exactly once"
        print("Phase 2 OK: offline restart displayed cached message before network and reconciled once.")

        # Phase 3: Switch to a second disposable environment with the SAME thread ID and verify isolation.
        phase2.enter_context(running(second["cmd"], base_env, directory, "server-second.log"))
        client.call({"cmd": "connect-saved-primary", "id": "env-second"})
        wait_for_dump(
            client,
            lambda d: d["serverUrl"] == second["url"] and any(t["id"] == pinned for t in d["threads"]),
            "switch to second environment after threads.reset()",
        )
        client.call({"cmd": "select", "id": pinned})
        second_view = wait_for_dump(
            client,
            lambda d: (
                d["selected"] == pinned
                and d["timeline"]
                and d["timeline"]["synchronized"]
                and second["marker"] in d["messages"]
            ),
            "second environment thread synced with distinct content",
        )
        assert primary["marker"] not in second_view["messages"], "primary rows leaked into second env"
        until(
            lambda: cached_text(second["url"]) == second["marker"],
            "second environment rows stored in threads.sqlite3",
        )
        assert cached_text(primary["url"]) == primary["marker"], "primary environment rows overwritten"
        print("Phase 3 OK: same thread ID remained isolated across distinct environments in UI and SQLite.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path, help="Path to automation-enabled conn-app binary")
    parser.add_argument("server", type=Path, help="Path to conn-server binary")
    parser.add_argument("--keep-dir", type=Path, default=None, help="Optional directory to keep artifacts")
    args = parser.parse_args()
    if args.keep_dir is not None:
        args.keep_dir.mkdir(parents=True, exist_ok=True)
        prove(args.app, args.server, args.keep_dir)
    else:
        with tempfile.TemporaryDirectory(prefix="conn-late-connect-") as tmp:
            prove(args.app, args.server, Path(tmp))


if __name__ == "__main__":
    main()
