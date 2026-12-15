#!/usr/bin/env python3
"""Verify that Conn Desktop keeps running threads and pending questions current on disk.

Pass the automation-enabled conn-app binary and the `replay_server` example (conn-server with
the engine's scripted fake provider). Run in the disposable Apple guest. All server, app and
project data live in a private temp directory; nothing touches an installed client or server.

The fixture: one project with `--idle` finished threads and `--running` threads whose turns hang
(the fake provider's `hang` script), plus a running side chat (an unlisted child) of the newest
running thread. A second WebSocket client stands in for another device: it steers each running
thread with a distinct marker, raises a question on the oldest idle thread, answers that question
and finally ends every running turn.

Phases (each prints its timings):
1. online   - without selecting or hovering any of them, every running thread, the child and the
              idle thread's question reach the app's SQLite; a selected thread shows a new
              message while the user types, and the typed text is intact.
2. offline  - cut the app's network (a TCP gate between app and server; the server and its
              running turns carry on), restart the app; a never-opened running thread below the
              old cutoff and the question thread draw their latest items and the unanswered
              question from disk before any server response.
3. reconnect- restore the gate; the question is answered and every turn ends elsewhere; the
              app's SQLite converges with nothing the server lacks, no stale prompt and one
              environment; idle streams fall back under the cap; a message sent offline is
              delivered once.
4. missing  - restart with the device database deleted; the app rebuilds the running threads.

`--expect-baseline` inverts phase 1: it reports which threads stay stale and stops, to show the
failure of a build without the fix.
"""
import argparse
import base64
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e import AutomationClient  # noqa: E402

TIMEOUT = 60


def until(check, description, timeout=TIMEOUT, interval=0.05):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(interval)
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
                proc.wait(10)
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
            time.sleep(5)
    try:
        yield
    finally:
        lock.rmdir()


class Ws:
    """A minimal RFC 6455 client speaking the server's Effect RPC frames (`conn-ws`)."""

    def __init__(self, port, token):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=30)
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall((
            f"GET /ws?orchestrationProtocol=2 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
            f"Authorization: Bearer {token}\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("websocket handshake closed")
            head += chunk
        status = head.split(b"\r\n", 1)[0]
        if b" 101 " not in status:
            raise RuntimeError(f"websocket handshake failed: {status!r}")
        self.buffer = head.split(b"\r\n\r\n", 1)[1]
        self.next_id = 0

    def _read(self, n):
        while len(self.buffer) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise RuntimeError("websocket closed")
            self.buffer += chunk
        out, self.buffer = self.buffer[:n], self.buffer[n:]
        return out

    def _send_frame(self, opcode, payload):
        mask = os.urandom(4)
        header = bytes([0x80 | opcode])
        n = len(payload)
        if n < 126:
            header += bytes([0x80 | n])
        elif n < 65536:
            header += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            header += bytes([0x80 | 127]) + struct.pack(">Q", n)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(header + mask + masked)

    def send(self, value):
        self._send_frame(0x1, json.dumps(value).encode())

    def recv(self):
        message = b""
        while True:
            b0, b1 = self._read(2)
            opcode, n = b0 & 0x0F, b1 & 0x7F
            if n == 126:
                n = struct.unpack(">H", self._read(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", self._read(8))[0]
            payload = self._read(n)
            if opcode == 0x9:
                self._send_frame(0xA, payload)
                continue
            if opcode == 0x8:
                raise RuntimeError("websocket closed by server")
            if opcode in (0x1, 0x2, 0x0):
                message += payload
                if b0 & 0x80:
                    break
        value = json.loads(message)
        return value if isinstance(value, list) else [value]

    def call(self, tag, payload):
        self.next_id += 1
        rid = self.next_id
        self.send({"_tag": "Request", "id": rid, "tag": tag, "payload": payload, "headers": []})
        while True:
            for frame in self.recv():
                if frame.get("_tag") == "Exit" and frame.get("requestId") == rid:
                    exit_ = frame["exit"]
                    if exit_.get("_tag") != "Success":
                        raise RuntimeError(f"{tag} failed: {json.dumps(exit_)[:400]}")
                    return exit_.get("value")
                if frame.get("_tag") == "Pong":
                    continue

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class Device:
    """The other device: dispatches orchestration commands over its own connection."""

    def __init__(self, port, token, project):
        self.port, self.token, self.project = port, token, project
        self.ws = None
        self.counter = 0
        self.runs = {}

    def connect(self):
        self.close()
        self.ws = Ws(self.port, self.token)

    def close(self):
        if self.ws:
            self.ws.close()
            self.ws = None

    def command(self, command):
        self.counter += 1
        command.setdefault("commandId", f"cmd-{os.getpid()}-{self.counter}")
        for attempt in range(3):
            try:
                return self.ws.call("orchestration.dispatchCommand", command)
            except (OSError, RuntimeError) as err:
                if "failed:" in str(err) or attempt == 2:
                    raise
                self.connect()

    def create(self, thread, title):
        self.command({
            "type": "thread.create", "threadId": thread, "projectId": self.project,
            "title": title,
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default", "branch": None,
            "worktreePath": None, "createdBy": "user", "creationSource": "web"})

    def say(self, thread, text):
        """Starts a new turn with `text` (a fake-provider script name or anything to echo)."""
        self.counter += 1
        self.runs[thread] = self.runs.get(thread, 0) + 1
        self.command({
            "type": "message.dispatch", "threadId": thread,
            "messageId": f"message:{thread}:{self.counter}", "text": text, "attachments": [],
            "dispatchMode": {"type": "start_immediately"}, "createdBy": "user",
            "creationSource": "web"})
        return f"run:{thread}:{self.runs[thread]}"

    def steer(self, thread, text):
        """Steers the running turn: the fake answers `steered: <text>` and ends the turn."""
        self.counter += 1
        self.command({
            "type": "message.dispatch", "threadId": thread,
            "messageId": f"message:{thread}:{self.counter}", "text": text, "attachments": [],
            "dispatchMode": {"type": "steer_active",
                             "targetRunId": f"run:{thread}:{self.runs[thread]}"},
            "createdBy": "user", "creationSource": "web"})

    def side_chat(self, parent, child):
        self.command({
            "type": "thread.fork", "sourceThreadId": parent, "targetThreadId": child,
            "sourcePoint": {"type": "latest_stable"}, "sideChat": True,
            "title": "Side chat", "createdBy": "user", "creationSource": "web"})

    def answer(self, thread, request, answer):
        self.command({"type": "runtime-request.respond", "threadId": thread,
                      "requestId": request, "answers": {"q": answer}})


class Disk:
    """Read-only view of the app's device database."""

    def __init__(self, path, env):
        self.path, self.env = path, env

    def query(self, sql, args=()):
        if not self.path.is_file():
            return []
        try:
            with sqlite3.connect(self.path.as_uri() + "?mode=ro", uri=True, timeout=5) as db:
                return db.execute(sql, args).fetchall()
        except sqlite3.OperationalError:
            return []

    def texts(self, thread):
        rows = self.query("SELECT id, json_extract(body,'$.text') FROM rows WHERE env=? AND "
                          "thread=? AND kind='turnItems'", (self.env, thread))
        return [(i, t) for i, t in rows if t is not None]

    def has_text(self, thread, text):
        return any(t == text for _, t in self.texts(thread))

    def question(self, thread, request):
        item = self.query("SELECT body FROM rows WHERE env=? AND thread=? AND kind='turnItems' "
                          "AND json_extract(body,'$.requestId')=?", (self.env, thread, request))
        req = self.query("SELECT json_extract(body,'$.status') FROM rows WHERE env=? AND "
                         "thread=? AND kind='runtimeRequests' AND id=?",
                         (self.env, thread, request))
        if not item:
            return None
        body = json.loads(item[0][0])
        return {
            "status": req[0][0] if req else None,
            "itemStatus": body.get("status"),
            "answered": body.get("questionAnswer") is not None,
            "questions": [{"question": q.get("question"),
                           "options": [o.get("label") for o in q.get("options", [])]}
                          for q in body.get("questions", [])],
        }

    def opened_at(self, thread):
        rows = self.query("SELECT opened_at FROM threads WHERE env=? AND thread=?",
                          (self.env, thread))
        return rows[0][0] if rows else None

    def envs(self):
        return {r[0] for r in self.query("SELECT DISTINCT env FROM rows")}


def wait_for_dump(client, condition, description, timeout=TIMEOUT):
    def check():
        data = client.call({"cmd": "dump"})
        return data if condition(data) else None
    return until(check, description, timeout)


def ms(seconds):
    return f"{seconds * 1000:.0f} ms"


class Gate:
    """A TCP forwarder between the app and the server that can cut the app off.

    Closing it drops every forwarded connection and refuses new ones, as a lost network would,
    while the server and its running turns carry on for the other device.
    """

    def __init__(self, target_port):
        self.target = target_port
        self.listener = socket.socket()
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(64)
        self.port = self.listener.getsockname()[1]
        self.open = True
        self.pairs = []
        self.lock = threading.Lock()
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            if not self.open:
                client.close()
                continue
            try:
                upstream = socket.create_connection(("127.0.0.1", self.target))
            except OSError:
                client.close()
                continue
            with self.lock:
                self.pairs.append((client, upstream))
            for a, b in ((client, upstream), (upstream, client)):
                threading.Thread(target=self._pipe, args=(a, b), daemon=True).start()

    @staticmethod
    def _pipe(a, b):
        try:
            while True:
                data = a.recv(65536)
                if not data:
                    break
                b.sendall(data)
        except OSError:
            pass
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def cut(self):
        self.open = False
        with self.lock:
            pairs, self.pairs = self.pairs, []
        for pair in pairs:
            for s in pair:
                try:
                    s.shutdown(socket.SHUT_RDWR)
                    s.close()
                except OSError:
                    pass

    def restore(self):
        self.open = True


def prove(app, server_bin, directory, running_count, idle_count, expect_baseline):
    home = directory / "home"
    home.mkdir()
    config = directory / "config"
    automation = directory / "automation-port"
    token_file = directory / "bearer"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    state = directory / "state"
    server = [server_bin, "serve", "--host", "127.0.0.1", "--port", str(port), "--state-dir",
              state, "--sdk-host", "/usr/bin/false", "--no-browser"]
    gate = Gate(port)
    url = f"http://127.0.0.1:{gate.port}/"
    env = dict(os.environ, HOME=str(home), CONN_GPUI_SERVER=url, CONN_GPUI_CONFIG_DIR=str(config),
               CONN_GPUI_ORBIT_SYNC="0", CONN_GPUI_PERF_LOG="1",
               CONN_GPUI_AUTOMATION=str(automation), CONN_GPUI_DISABLE_CONTROL_SOCKET="1",
               CONN_GPUI_TOKEN_FILE=str(token_file))
    for key in ("https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"):
        env.pop(key, None)
    project_dir = directory / "project"
    project_dir.mkdir()
    subprocess.run([server_bin, "project", "add", project_dir, "--state-dir", state, "--title",
                    "Sync proof"], check=True, env=env, stdout=subprocess.DEVNULL)
    with token_file.open("wb") as out:
        subprocess.run([server_bin, "auth", "session", "issue", "--state-dir", state,
                        "--token-only"], env=env, stdout=out, check=True)
    token = token_file.read_text().strip()
    disk = Disk(config / "threads.sqlite3", url)
    device = Device(port, token, None)
    report = {"directory": str(directory), "running": running_count, "idle": idle_count,
              "env": url}

    idle = [f"idle-{n:02}" for n in range(idle_count)]
    work = [f"run-{n:02}" for n in range(running_count)]
    focus = "focus"
    parent = work[-1]
    child = "child-side"
    question_thread = idle[0]
    streaming = work + [child]

    def start_app(stack):
        stack.enter_context(gui_lock())
        automation.unlink(missing_ok=True)
        proc = stack.enter_context(running([app], env, directory, "gpui.log"))

        def listening():
            if proc.poll() is not None:
                raise RuntimeError(f"GPUI exited with {proc.returncode}. See {directory/'gpui.log'}")
            return automation.exists() and automation.read_text().strip()
        until(listening, "GPUI automation")
        client = AutomationClient(int(automation.read_text()))
        stack.callback(client.close)
        return client

    def shell_activity(client):
        return {t["id"]: t["activity"] for t in client.call({"cmd": "dump"})["threads"]}

    def messages(data):
        return data.get("messages") or []

    with ExitStack() as everything:
        # One server for every phase: a restart would end the hanging turns.
        everything.enter_context(running(server, env, directory, "server.log"))
        everything.callback(device.close)
        everything.callback(gate.cut)
        until(lambda: _connects(port), "server listening")
        device.project = until(lambda: _project(state), "the imported project")
        device.connect()
        # Fixture: finished idle threads, then hanging running threads (oldest first), a
        # running side chat of the newest, and the thread the user will look at.
        for n, thread in enumerate(idle):
            device.create(thread, f"Idle {n:02}")
            device.say(thread, f"idle answer {n:02}")
            time.sleep(0.02)
        for n, thread in enumerate(work):
            device.create(thread, f"Running {n:02}")
            device.say(thread, "hang")
            time.sleep(0.02)
        device.side_chat(parent, child)
        # A side chat's first message carries the parent's context, so it only echoes.
        device.say(child, "side hello")
        until(lambda: _run_status(state, f"run:{child}:1") == "completed", "the side chat reply")
        device.say(child, "hang")
        device.create(focus, "Focus")
        device.say(focus, "focus answer")
        print(f"Fixture: {idle_count} idle threads, {running_count} running threads (fake "
              f"provider `hang`), running side chat {child} of {parent}, selected thread "
              f"{focus}. Never-opened {work[0]} is the oldest running thread, below the old "
              "20-thread cutoff.", flush=True)

        # Phase 1: online, only `focus` selected.
        with ExitStack() as online:
            client = start_app(online)
            client.call({"cmd": "select", "id": focus})
            wait_for_dump(client, lambda d: d["selected"] == focus and d["timeline"]
                          and d["timeline"]["synchronized"], "the selected focus thread")
            until(lambda: all(a == "Working" for t, a in shell_activity(client).items()
                              if t in streaming) and len(set(shell_activity(client))
                                                         & set(streaming)) == len(streaming),
                  "every running thread working in the shell")
            print(f"Online: the shell shows all {len(streaming)} running threads working.",
                  flush=True)

            # Distinct new messages on every running thread, the child included.
            markers = {t: f"fresh {t}" for t in streaming}
            sent = time.monotonic()
            for thread, marker in markers.items():
                device.steer(thread, marker)
            arrived = {}

            def all_arrived():
                now = time.monotonic()
                for thread, marker in markers.items():
                    if thread not in arrived and disk.has_text(thread, f"steered: {marker}"):
                        arrived[thread] = now - sent
                return len(arrived) == len(markers)
            try:
                until(all_arrived, "every steered marker on disk", timeout=30)
            except RuntimeError:
                missing = sorted(set(markers) - set(arrived))
                report["staleThreads"] = missing
                report["currentThreads"] = sorted(arrived)
                print(f"STALE: {len(missing)} of {len(markers)} running threads never reached "
                      f"SQLite within 30 s: {missing}", flush=True)
                if expect_baseline:
                    print(json.dumps(report, indent=2))
                    return report
                raise
            if expect_baseline:
                raise RuntimeError("baseline unexpectedly kept every running thread current")
            latencies = sorted(arrived.values())
            report["markerLatencyMs"] = {"median": round(latencies[len(latencies) // 2] * 1000),
                                         "max": round(latencies[-1] * 1000)}
            assert disk.opened_at(work[0]) == 0, disk.opened_at(work[0])
            print(f"Online: {len(arrived)} distinct steered messages reached SQLite without "
                  f"selection or hover; median {ms(latencies[len(latencies) // 2])}, slowest "
                  f"{ms(latencies[-1])} ({max(arrived, key=arrived.get)}). {work[0]} was never "
                  "opened (opened_at 0).", flush=True)

            # A steer ends the turn: start each again so the threads stay running.
            for thread in streaming:
                device.say(thread, "hang")

            # A question raised on an idle, never-opened thread beyond the idle cap.
            asked = time.monotonic()
            run = device.say(question_thread, "question")
            request = f"question:{run}"
            q = until(lambda: (lambda v: v if v and v["status"] == "pending" and v["questions"]
                               else None)(disk.question(question_thread, request)),
                      "the idle thread's question on disk", timeout=30)
            report["questionMs"] = round((time.monotonic() - asked) * 1000)
            report["question"] = q
            print(f"Online: the question on idle {question_thread} reached SQLite "
                  f"{report['questionMs']} ms after it was asked: {q['questions']}, request "
                  f"{q['status']}.", flush=True)

            # The selected thread takes a new message while the user types.
            # The textarea's own AX node comes and goes; the card's is stable. Its text field
            # fills the card's top, so a click 30 pt below the card's top edge focuses it.
            card = until(lambda: client.call({"cmd": "query", "axId": "composer.card"})["matches"],
                         "the composer card")[0]["bounds"]
            client.call({"cmd": "click", "x": card["x"] + card["width"] / 2, "y": card["y"] + 30})
            typed = "draft typed while background threads stream"
            client.call({"cmd": "type", "text": typed})
            for thread in work[:10]:
                device.steer(thread, f"burst {thread}")
            before = time.monotonic()
            device.say(focus, "selected ping")
            shown = wait_for_dump(client, lambda d: d["selected"] == focus and any(
                "echo: selected ping" in m for m in messages(d)), "the selected reply",
                timeout=30)
            report["selectedMs"] = round((time.monotonic() - before) * 1000)
            assert shown.get("composerText") == typed, shown.get("composerText")
            print(f"Online: the selected thread showed its new reply {report['selectedMs']} ms "
                  "after dispatch while 10 background threads streamed; the composer kept all "
                  f"{len(typed)} typed characters.", flush=True)
            for thread in work[:10]:
                device.say(thread, "hang")
            sync = until(lambda: client.call({"cmd": "dump"}).get("sync"), "sync counts")
            report["syncOnline"] = sync
            print(f"Online: subscriptions {json.dumps(sync)}", flush=True)
            client.call({"cmd": "screenshot", "path": str(directory / "online.png")})
            # Clear the typed draft so the next launch starts clean, and let writes land.
            client.call({"cmd": "press", "key": "cmd-a"})
            client.call({"cmd": "press", "key": "backspace"})
            time.sleep(1.0)

        # Phase 2: cut the network, then restart and open from disk.
        gate.cut()
        with ExitStack() as offline:
            client = start_app(offline)
            started = time.monotonic()
            client.call({"cmd": "select", "id": work[0]})
            cold = wait_for_dump(client, lambda d: d["selected"] == work[0] and any(
                f"steered: fresh {work[0]}" in m for m in messages(d)),
                f"never-opened {work[0]} from disk")
            report["offlineOpenMs"] = round((time.monotonic() - started) * 1000)
            assert not cold["timeline"]["synchronized"], "no server answered"
            started = time.monotonic()
            client.call({"cmd": "select", "id": question_thread})
            shown = wait_for_dump(client, lambda d: d["selected"] == question_thread and any(
                q["question"] == "Go on?" for p in d.get("questions") or []
                for q in p["questions"]), "the unanswered question from disk")
            report["offlineQuestionMs"] = round((time.monotonic() - started) * 1000)
            report["offlineQuestion"] = shown["questions"]
            report["offlineStatus"] = shown["status"]
            assert not shown["timeline"]["synchronized"], "no server answered"
            client.call({"cmd": "screenshot", "path": str(directory / "offline-question.png")})
            print(f"Offline: after a restart with the network cut, never-opened {work[0]} drew "
                  f"its latest message from disk in {report['offlineOpenMs']} ms, and "
                  f"{question_thread} its unanswered question {shown['questions']} in "
                  f"{report['offlineQuestionMs']} ms (status {shown['status']}, not "
                  "synchronized).", flush=True)
            # A message typed offline goes to the outbox.
            client.call({"cmd": "select", "id": focus})
            wait_for_dump(client, lambda d: d["selected"] == focus, "focus offline")
            client.call({"cmd": "send", "text": "sent while offline"})

            # Phase 3: reconnect; answer elsewhere; end every turn.
            client.call({"cmd": "select", "id": question_thread})
            gate.restore()
            wait_for_dump(client, lambda d: d["selected"] == question_thread and d["timeline"]
                          and d["timeline"]["synchronized"], "reconnected question thread")
            answered = time.monotonic()
            device.answer(question_thread, request, "yes")
            until(lambda: (lambda v: v and v["status"] != "pending")(
                disk.question(question_thread, request)), "the resolved request on disk")
            wait_for_dump(client, lambda d: not d.get("questions"), "the question card cleared")
            report["resolveMs"] = round((time.monotonic() - answered) * 1000)
            finals = {t: f"final {t}" for t in streaming}
            ended = time.monotonic()
            for thread, marker in finals.items():
                device.steer(thread, marker)
            until(lambda: all(disk.has_text(t, f"steered: {m}") for t, m in finals.items()),
                  "every final message on disk", timeout=30)
            report["finalMs"] = round((time.monotonic() - ended) * 1000)
            until(lambda: all(shell_activity(client).get(t) == "Idle" for t in finals),
                  "every thread idle")
            # Nothing on disk more often than on the server, and each unique marker once.
            duplicates = {}
            for thread in streaming + [focus, question_thread]:
                texts = [t for _, t in disk.texts(thread)]
                server_texts = _server_texts(state, thread)
                extra = {t for t in texts if texts.count(t) > server_texts.count(t)}
                markers_seen = [t for t in texts if t.startswith(("steered: fresh ",
                                                                  "steered: final "))]
                if extra or len(markers_seen) != len(set(markers_seen)):
                    duplicates[thread] = sorted(extra)
            assert not duplicates, duplicates
            assert disk.envs() == {url}, disk.envs()
            q = disk.question(question_thread, request)
            assert q["answered"] and q["status"] != "pending", q
            report["resolvedQuestion"] = q
            offline_sent = until(lambda: _server_messages(state, focus, "sent while offline"),
                                 "the offline message on the server")
            time.sleep(2)
            offline_sent = _server_messages(state, focus, "sent while offline")
            assert offline_sent == 1, offline_sent
            print(f"Reconnect: the answer from the other device cleared the question card in "
                  f"{report['resolveMs']} ms; the final messages of {len(finals)} threads reached "
                  f"SQLite in {report['finalMs']} ms and every thread turned idle; no duplicate "
                  f"rows or texts; every row is under {url}; the message sent offline reached "
                  "the server once.", flush=True)
            # Idle threads leave their live streams once their final events are in.
            sync = until(lambda: (lambda s: s if s and all(
                v["idle"] <= 20 and v["lingering"] == 0 and v["active"] == 0
                for v in s.values()) else None)(client.call({"cmd": "dump"}).get("sync")),
                "idle subscriptions back under the cap", timeout=90)
            report["syncIdle"] = sync
            print(f"Reconnect: after the linger, subscriptions {json.dumps(sync)}", flush=True)
            client.call({"cmd": "screenshot", "path": str(directory / "reconnected.png")})

        # Phase 4: a missing device database rebuilds.
        for suffix in ("", "-wal", "-shm"):
            Path(str(disk.path) + suffix).unlink(missing_ok=True)
        for thread in work[:3]:
            device.say(thread, "hang")
        with ExitStack() as fresh:
            client = start_app(fresh)
            until(lambda: all(disk.has_text(t, f"steered: final {t}") for t in work[:3]),
                  "rebuilt running threads", timeout=30)
            for thread in work[:3]:
                device.steer(thread, f"end {thread}")
            until(lambda: all(disk.has_text(t, f"steered: end {t}") for t in work[:3]),
                  "the rebuilt threads' new messages", timeout=30)
            print("Missing cache: with the device database deleted, the app started and "
                  f"rebuilt {', '.join(work[:3])} in the background, then kept them current.",
                  flush=True)
    print(json.dumps(report, indent=2))
    return report


def _connects(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.5):
            return True
    except OSError:
        return False


def _project(state):
    try:
        with sqlite3.connect((state / "engine.sqlite").as_uri() + "?mode=ro", uri=True) as db:
            row = db.execute("SELECT id FROM projects").fetchone()
    except sqlite3.OperationalError:
        return None
    return row and row[0]


def _run_status(state, run):
    try:
        with sqlite3.connect((state / "engine.sqlite").as_uri() + "?mode=ro", uri=True) as db:
            row = db.execute("SELECT json_extract(body,'$.status') FROM entities WHERE "
                             "kind='runs' AND id=?", (run,)).fetchone()
    except sqlite3.OperationalError:
        return None
    return row and row[0]


def _server_texts(state, thread):
    with sqlite3.connect((state / "engine.sqlite").as_uri() + "?mode=ro", uri=True) as db:
        rows = db.execute("SELECT json_extract(body,'$.text') FROM entities WHERE thread_id=? "
                          "AND kind='turnItems'", (thread,)).fetchall()
    return [r[0] for r in rows if r[0] is not None]


def _server_messages(state, thread, text):
    with sqlite3.connect((state / "engine.sqlite").as_uri() + "?mode=ro", uri=True) as db:
        rows = db.execute("SELECT COUNT(*) FROM entities WHERE thread_id=? AND kind='messages' "
                          "AND json_extract(body,'$.text')=?", (thread, text)).fetchone()
    return rows[0]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("app", type=Path)
    parser.add_argument("server", type=Path, help="the replay_server example")
    parser.add_argument("--running", type=int, default=26)
    parser.add_argument("--idle", type=int, default=24)
    parser.add_argument("--expect-baseline", action="store_true")
    args = parser.parse_args()
    directory = Path(tempfile.mkdtemp(prefix="gpui-background-sync-", dir="/tmp"))
    print(f"Proof directory: {directory}", flush=True)
    prove(args.app.resolve(), args.server.resolve(), directory, args.running, args.idle,
          args.expect_baseline)
