#!/usr/bin/env python3
"""Prove Conn Desktop's history window: ten turns on disk before a thread is opened, and older
pages arriving above the reader without moving what is painted.

Pass the automation-enabled conn-app binary and the `replay_server` example (conn-server with the
engine's scripted fake provider). Run in the disposable Apple guest. Server, app, project and
screenshots live in one private temp directory. The app reaches the server only through this
script's TCP relay, so "offline" cuts that relay alone: the guest's network, the VM control
channel and the agent stay up.

Fixture (`history_fixture.py`): 26 active threads and a running side chat (27), 12 finished
turns each with 56 collapsed tool rows and an assistant update per turn (ten turns are over
the server window's 500 items), then a running 13th turn;
never-opened `act-00` has a turn of 85 rows (83 activity rows); `nick` is Nick's one-turn case
(119 items, updates at 1/56/100, a 4,931-character Markdown answer at 117); `pager` has 80 turns
with long answers; `ask` is idle with a question; `focus` stays selected.

Phases (`--phases`, default all):
- depth    every active thread, unopened and unhovered, holds its latest ten turns and its new
           activity in SQLite; a question with options and a final reply after a thread goes
           idle land too, and the finished window stays.
- offline  cut the relay; switch to never-opened threads, then cold restart offline: each draws
           its latest turn on first display and scrolls back through ten turns from disk.
- delayed  relay with added latency; rapid switches end on the right thread with its content at
           once, and scrolling ten turns needs no server.
- scroll   Nick's case: scroll slightly up and back; the long thread: cross four delayed older
           pages. Painted rows keep their screen Y across every prepend, no blank frame, no
           duplicate rows, and each page is asked for before the reader reaches the top.

`--expect-baseline` reports which checks fail instead of exiting non-zero, for a build
without the change.
"""
import argparse
from contextlib import ExitStack
import importlib.util
import json
from collections import Counter
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
_spec = importlib.util.spec_from_file_location("background_sync", HERE / "background-sync.py")
bs = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(bs)
import history_fixture as fx  # noqa: E402
from e2e import AutomationClient  # noqa: E402

PAGER_TURNS = 80
# Collapsed tool rows on each side of an active turn's update: about 60 items a turn, so ten turns
# pass the server snapshot's 500-item bound and one window cannot hold them.
TOOLS_HALF = 28
READY_TURNS = 10
ACTIVE = [f"act-{n:02}" for n in range(26)]
CHILD = "act-child"
STREAMING = ACTIVE + [CHILD]
WINDOW = (20, 41, 1440, 900)
# A point in the chat column, in window points.
CHAT_POINT = (900, 420)


class Relay(bs.Gate):
    """The #225 gate, plus added latency on replies and a count of history page requests."""

    def __init__(self, target_port):
        self.delay = 0.0
        self.history_requests = []
        super().__init__(target_port)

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
            threading.Thread(target=self._up, args=(client, upstream), daemon=True).start()
            threading.Thread(target=self._down, args=(upstream, client), daemon=True).start()

    def _up(self, a, b):
        try:
            while True:
                data = a.recv(65536)
                if not data:
                    break
                if b"/history" in data and data.startswith(b"GET "):
                    line = data.split(b"\r\n", 1)[0].decode(errors="replace")
                    self.history_requests.append((time.monotonic(), line))
                b.sendall(data)
        except OSError:
            pass
        self._close(a, b)

    def _down(self, a, b):
        try:
            while True:
                data = a.recv(65536)
                if not data:
                    break
                if self.delay:
                    time.sleep(self.delay)
                b.sendall(data)
        except OSError:
            pass
        self._close(a, b)

    @staticmethod
    def _close(a, b):
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


class Checks:
    def __init__(self):
        self.results = []

    def check(self, name, ok, detail):
        self.results.append({"check": name, "ok": bool(ok), "detail": detail})
        print(f"[{'PASS' if ok else 'FAIL'}] {name}: {detail}", flush=True)
        return ok


def server_db(state):
    return sqlite3.connect((state / "engine.sqlite").as_uri() + "?mode=ro", uri=True, timeout=5)


def server_window(state, thread, turns=READY_TURNS):
    """The ids of the thread's own timeline from its `turns`-th newest turn start, and those
    starts' texts, as the server holds them."""
    with server_db(state) as db:
        rows = db.execute(
            "SELECT id, ordinal, json_extract(body,'$.type'), json_extract(body,'$.inputIntent'), "
            "json_extract(body,'$.text') FROM entities WHERE thread_id=? AND kind='turnItems' "
            "ORDER BY ordinal", (thread,)).fetchall()
    starts = [r for r in rows if r[2] == "user_message" and r[3] in ("turn_start", "queued_turn")]
    first = starts[-turns][1] if len(starts) >= turns else (rows[0][1] if rows else 0)
    return [r[0] for r in rows if r[1] >= first], [r[4] for r in starts[-turns:]], len(starts)


def disk_ids(disk, thread):
    return {r[0] for r in disk.query("SELECT id FROM rows WHERE env=? AND thread=? AND "
                                     "kind='turnItems'", (disk.env, thread))}


def disk_turns(disk, thread):
    return disk.query(
        "SELECT COUNT(*) FROM rows WHERE env=? AND thread=? AND kind='turnItems' AND "
        "json_extract(body,'$.type')='user_message' AND "
        "json_extract(body,'$.inputIntent') IN ('turn_start','queued_turn')",
        (disk.env, thread))[0][0] if disk.path.is_file() else 0


# --- Frames: screenshots as BMP rows, compared by row signature. ---------------------------

def frame(client, directory, name):
    png = directory / "frames" / f"{name}.png"
    client.call({"cmd": "screenshot", "path": str(png)})
    bmp = png.with_suffix(".bmp")
    subprocess.run(["sips", "-s", "format", "bmp", str(png), "--out", str(bmp)],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return Frame(bmp)


class Frame:
    """Rows of the chat column (between the sidebar and the right edge) as byte strings."""

    def __init__(self, path):
        data = path.read_bytes()
        offset = int.from_bytes(data[10:14], "little")
        width = int.from_bytes(data[18:22], "little", signed=True)
        height = int.from_bytes(data[22:26], "little", signed=True)
        bpp = int.from_bytes(data[28:30], "little") // 8
        stride = (width * bpp + 3) & ~3
        top_down = height < 0
        height = abs(height)
        scale = width / WINDOW[2]
        x0, x1 = int(330 * scale) * bpp, int((WINDOW[2] - 40) * scale) * bpp
        # The 44 pt header and the composer stay put: compare the timeline band only.
        y0, y1 = int(60 * scale), height - int(190 * scale)
        self.rows = []
        for y in range(y0, y1):
            src = y if top_down else height - 1 - y
            start = offset + src * stride
            self.rows.append(data[start + x0:start + x1])
        self.scale = scale
        self.path = path

    def content(self):
        """Indices of rows that are not one flat colour."""
        out = []
        for i, row in enumerate(self.rows):
            if row.count(row[:4]) * 4 != len(row):
                out.append(i)
        return out

    def ink(self):
        return len(self.content()) / max(1, len(self.rows))


def shift(before, after, limit=900):
    """The vertical shift (in window points) that best maps `before`'s content rows onto
    `after`, and the share of them that match exactly at that shift."""
    index = {}
    for i, row in enumerate(after.rows):
        index.setdefault(row, []).append(i)
    seen = {}
    for row in before.rows:
        seen[row] = seen.get(row, 0) + 1
    votes = {}
    # Only rows that occur once in each frame: repeated lines (table rules, blank text lines)
    # would vote for every offset.
    content = [i for i in before.content() if seen[before.rows[i]] == 1]
    for i in content:
        for j in index.get(before.rows[i], ())[:1] if len(index.get(before.rows[i], ())) == 1 else ():
            d = j - i
            if abs(d) <= limit * before.scale:
                votes[d] = votes.get(d, 0) + 1
    if not votes or not content:
        return None, 0.0
    best = max(votes, key=votes.get)
    return round(best / before.scale, 1), votes[best] / len(content)


# --- App ------------------------------------------------------------------------------------

def painted(client):
    try:
        return client.call({"cmd": "painted"})
    except AssertionError:
        return None


def dump(client):
    return client.call({"cmd": "dump"})


def scroll(client, dy):
    client.call({"cmd": "scroll", "x": CHAT_POINT[0], "y": CHAT_POINT[1], "deltaY": dy})


def prove(app, server_bin, directory, phases, expect_baseline):
    checks = Checks()
    report = {"directory": str(directory)}
    home = directory / "home"
    home.mkdir()
    (directory / "frames").mkdir()
    config = directory / "config"
    automation = directory / "automation-port"
    token_file = directory / "bearer"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    state = directory / "state"
    server = [server_bin, "serve", "--host", "127.0.0.1", "--port", str(port), "--state-dir",
              state, "--sdk-host", "/usr/bin/false", "--no-browser"]
    relay = Relay(port)
    url = f"http://127.0.0.1:{relay.port}/"
    env = dict(os.environ, HOME=str(home), CONN_GPUI_SERVER=url, CONN_GPUI_CONFIG_DIR=str(config),
               CONN_GPUI_ORBIT_SYNC="0", CONN_GPUI_PERF_LOG="1",
               CONN_GPUI_AUTOMATION=str(automation), CONN_GPUI_DISABLE_CONTROL_SOCKET="1",
               CONN_GPUI_TOKEN_FILE=str(token_file),
               CONN_GPUI_WINDOW=",".join(map(str, WINDOW)))
    for key in ("https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY", "CARGO_HTTP_PROXY"):
        env.pop(key, None)
    project_dir = directory / "project"
    project_dir.mkdir()
    subprocess.run([server_bin, "project", "add", project_dir, "--state-dir", state, "--title",
                    "History proof"], check=True, env=env, stdout=subprocess.DEVNULL)
    with token_file.open("wb") as out:
        subprocess.run([server_bin, "auth", "session", "issue", "--state-dir", state,
                        "--token-only"], env=env, stdout=out, check=True)
    token = token_file.read_text().strip()
    disk = bs.Disk(config / "threads.sqlite3", url)
    device = bs.Device(port, token, None)

    def start_app(stack):
        stack.enter_context(bs.gui_lock())
        automation.unlink(missing_ok=True)
        proc = stack.enter_context(bs.running([app], env, directory, "gpui.log"))

        def listening():
            if proc.poll() is not None:
                raise RuntimeError(f"GPUI exited with {proc.returncode}. See {directory/'gpui.log'}")
            return automation.exists() and automation.read_text().strip()
        bs.until(listening, "GPUI automation")
        client = AutomationClient(int(automation.read_text()))
        stack.callback(client.close)
        return client

    def say_done(thread, text):
        run = device.say(thread, text)
        fx.wait_run(state, run)

    # --- Fixture -----------------------------------------------------------------------------
    t0 = time.monotonic()
    with ExitStack() as seeding:
        seeding.enter_context(bs.running(server, env, directory, "server.log"))
        bs.until(lambda: bs._connects(port), "server listening")
        device.project = bs.until(lambda: bs._project(state), "the imported project")
        device.connect()
        for n, thread in enumerate(ACTIVE):
            device.create(thread, f"Active {n:02}")
            if thread == ACTIVE[-1]:
                say_done(thread, f"{thread} turn 01: what changed in step 1?")
                device.side_chat(thread, CHILD)
                start = 2
            else:
                start = 1
            for k in range(start, 13):
                say_done(thread, f"{thread} turn {k:02}: what changed in step {k}?")
        for k in range(1, 13):
            say_done(CHILD, f"{CHILD} turn {k:02}: delegated step {k}")
        device.create("ask", "Ask")
        for k in range(1, 13):
            say_done("ask", f"ask turn {k:02}: short question {k}")
        device.create("nick", "Nick's long turn")
        for k in range(1, 4):
            say_done("nick", f"nick turn {k}: earlier context {k}")
        say_done("nick", "Investigate why older messages jump while scrolling")
        device.create("pager", "Long history")
        for k in range(1, PAGER_TURNS + 1):
            say_done("pager", f"pager turn {k:02}: summarize section {k}")
        device.create("focus", "Focus")
        for k in range(1, 3):
            say_done("focus", f"focus turn {k}")
        device.close()
    with sqlite3.connect(state / "engine.sqlite") as db:
        for thread in ACTIVE:
            runs = range(2, 13) if thread == ACTIVE[-1] else range(1, 13)
            for k in runs:
                middle = [("tool", TOOLS_HALF), ("update", f"Checked half of step {k}."),
                          ("tool", TOOLS_HALF)]
                if thread == ACTIVE[0] and k == 12:
                    middle = [("tool", 40), ("update", "Halfway through a long tool run."),
                              ("tool", 43)]
                fx.expand_turn(db, thread, k, middle)
        for k in range(1, 13):
            fx.expand_turn(db, CHILD, k, [("tool", TOOLS_HALF),
                                          ("update", f"Delegated check {k}."),
                                          ("tool", TOOLS_HALF)], delegated=True)
        nick_items = fx.expand_turn(db, "nick", 4, fx.nick_turn(),
                                    answer=fx.long_markdown("the history window answer", 4931 - len("\n\nEnd of the history window answer.")))
        for k in range(1, PAGER_TURNS + 1):
            fx.expand_turn(db, "pager", k, [("tool", 6), ("update", f"Reading section {k}.")],
                           answer=fx.long_markdown(f"section {k}", 500))
        db.commit()
    with server_db(state) as db:
        act00 = db.execute("SELECT COUNT(*) FROM entities WHERE thread_id=? AND kind='turnItems' "
                           "AND json_extract(body,'$.runId')=?",
                           (ACTIVE[0], f"run:{ACTIVE[0]}:12")).fetchone()[0]
        answer = db.execute("SELECT LENGTH(json_extract(body,'$.text')) FROM entities WHERE "
                            "thread_id='nick' AND kind='turnItems' AND "
                            "json_extract(body,'$.type')='assistant_message' ORDER BY ordinal "
                            "DESC LIMIT 1").fetchone()[0]
    report["fixture"] = {"seedSeconds": round(time.monotonic() - t0, 1), "nickItems": nick_items,
                         "nickAnswerChars": answer, "act00LongTurnRows": act00}
    print(f"Fixture: {json.dumps(report['fixture'])}", flush=True)

    with ExitStack() as everything:
        everything.enter_context(bs.running(server, env, directory, "server.log"))
        everything.callback(device.close)
        everything.callback(relay.cut)
        bs.until(lambda: bs._connects(port), "server listening again")
        device.connect()
        # Every active thread gets a running turn: the partial 13th turn.
        for thread in STREAMING:
            device.say(thread, "hang")
        if "depth" in phases or "offline" in phases or "delayed" in phases:
            online = ExitStack()
            client = phase_depth(checks, report, start_app, device, disk, state, directory,
                                 online)
            if "offline" in phases:
                phase_offline(checks, report, start_app, relay, disk, state, directory, online,
                              client)
            online.close()
        if "delayed" in phases:
            phase_delayed(checks, report, start_app, relay, state, directory)
        if "scroll" in phases:
            phase_scroll(checks, report, start_app, relay, state, directory)
    report["checks"] = checks.results
    (directory / "report.json").write_text(json.dumps(report, indent=2))
    failed = [c["check"] for c in checks.results if not c["ok"]]
    print(f"Report: {directory / 'report.json'}; {len(checks.results) - len(failed)} passed, "
          f"{len(failed)} failed{': ' + ', '.join(failed) if failed else ''}", flush=True)
    if failed and not expect_baseline:
        sys.exit(1)
    return report


def first_display(client, thread, expect, timeout=10):
    """Selects `thread` and polls until its first frame with rows; returns the time, whether
    `expect` was among the first drawn messages, and the dump."""
    started = time.monotonic()
    client.call({"cmd": "select", "id": thread})
    first = None
    while time.monotonic() - started < timeout:
        d = dump(client)
        if d["selected"] == thread and d.get("timeline") and d["timeline"]["entryCount"]:
            first = d
            break
        time.sleep(0.01)
    elapsed = time.monotonic() - started
    if first is None:
        return elapsed, False, None
    return elapsed, any(expect in m for m in first.get("messages") or []), first


def scroll_ten(client, state, thread, directory, label, steps=120):
    """Scrolls up until the thread's ten newest turn starts have all been drawn, or the steps
    run out; returns the turn starts seen and whether a history error showed."""
    _, starts, _ = server_window(state, thread)
    # A prompt text can repeat (two `hang` turns): every occurrence must be drawn.
    want = Counter(starts)
    seen = Counter()
    error = None
    for step in range(steps):
        d = dump(client)
        texts = Counter(m for m in d.get("messages") or [] if m in want)
        seen = Counter({s: max(seen[s], min(texts[s], n)) for s, n in want.items()})
        error = error or (d.get("chatMetrics") or {}).get("jumpError")
        if seen == want:
            break
        scroll(client, 600)
        time.sleep(0.05)
    frame(client, directory, f"{label}-top")
    return sum(seen.values()), len(starts), error


def phase_depth(checks, report, start_app, device, disk, state, directory, online):
    """Leaves the app running in `online` for the offline switch."""
    if True:
        client = start_app(online)
        try:
            launched = bs.until(lambda: dump(client).get("selected"), "the launch selection",
                                timeout=5)
        except RuntimeError:
            launched = None
        started = time.monotonic()
        client.call({"cmd": "select", "id": "focus"})
        bs.wait_for_dump(client, lambda d: d["selected"] == "focus" and d["timeline"]
                         and d["timeline"]["synchronized"], "the selected focus thread")

        def complete():
            missing = {}
            for thread in STREAMING:
                ids, _, _ = server_window(state, thread)
                lack = set(ids) - disk_ids(disk, thread)
                if lack:
                    missing[thread] = len(lack)
            return missing
        try:
            bs.until(lambda: not complete(), "ten turns of every active thread on disk",
                     timeout=60)
            depth_s = time.monotonic() - started
        except RuntimeError:
            depth_s = None
        missing = complete()
        turns = {t: disk_turns(disk, t) for t in STREAMING}
        report["depth"] = {"seconds": depth_s and round(depth_s, 2), "turnsOnDisk": turns,
                           "missingRows": missing}
        checks.check("depth.ten-turns-before-opening", not missing,
                     f"{len(STREAMING) - len(missing)}/{len(STREAMING)} active threads hold their "
                     f"last {READY_TURNS} turns (every row) in SQLite"
                     + (f" after {depth_s:.1f} s" if depth_s else f"; short: {missing}")
                     + f"; turn starts on disk min {min(turns.values())}, max "
                       f"{max(turns.values())}")
        # The app selects the newest thread at launch before the proof selects `focus`; that
        # one opening is the app's, every other active thread must stay unopened.
        opened = [t for t in STREAMING if disk.opened_at(t) and t != launched]
        report["launchSelection"] = launched
        checks.check("depth.unopened", not opened, f"opened_at 0 for every active thread "
                     f"except the launch selection {launched!r}"
                     f"{'' if not opened else f'; opened: {opened}'}")
        # New activity on every active thread lands too; a steer ends the turn (the thread goes
        # idle with a final reply), then a new turn starts.
        markers = {t: f"fresh {t}" for t in STREAMING}
        sent = time.monotonic()
        for thread, marker in markers.items():
            device.steer(thread, marker)
        try:
            bs.until(lambda: all(disk.has_text(t, f"steered: {m}") for t, m in markers.items()),
                     "every steered reply on disk", timeout=30)
            ok = True
        except RuntimeError:
            ok = False
        checks.check("depth.new-activity", ok, f"steered replies of {len(markers)} threads on "
                     f"disk in {time.monotonic() - sent:.2f} s")
        bs.until(lambda: all(a == "Idle" for t, a in
                             {x["id"]: x["activity"] for x in dump(client)["threads"]}.items()
                             if t in STREAMING), "every steered thread idle", timeout=30)
        time.sleep(1.0)
        kept = {t: sorted(set(server_window(state, t)[0]) - disk_ids(disk, t)) for t in STREAMING}
        kept = {t: len(v) for t, v in kept.items() if v}
        checks.check("depth.idle-keeps-window", not kept,
                     "after each thread went idle with its final reply, its last ten turns stay "
                     f"on disk{'' if not kept else f'; short: {kept}'}")
        asked = time.monotonic()
        run = device.say("ask", "question")
        request = f"question:{run}"
        q = bs.until(lambda: (lambda v: v if v and v["status"] == "pending" and v["questions"]
                              else None)(disk.question("ask", request)), "the question on disk",
                     timeout=30)
        checks.check("depth.question", q["questions"] and q["questions"][0]["options"],
                     f"question with options {q['questions']} on disk in "
                     f"{time.monotonic() - asked:.2f} s")
        ids, _, _ = server_window(state, "ask")
        checks.check("depth.question-thread-window", not set(ids) - disk_ids(disk, "ask"),
                     f"idle `ask` holds its last {READY_TURNS} turns with the question")
        for thread in STREAMING:
            device.say(thread, "hang")
        ids, _, _ = server_window(state, ACTIVE[0])
        try:
            bs.until(lambda: not set(server_window(state, ACTIVE[0])[0])
                     - disk_ids(disk, ACTIVE[0]), "the new turn of act-00 on disk", timeout=30)
            ok = True
        except RuntimeError:
            ok = False
        checks.check("depth.new-turn-window", ok, "after a new turn starts, act-00 holds its "
                     f"last {READY_TURNS} turns again")
        frame(client, directory, "depth-focus")
        time.sleep(1.0)
    return client


def phase_offline(checks, report, start_app, relay, disk, state, directory, online, client):
    # The app from the depth phase is still running with `focus` selected: cut only its relay
    # (the server, VM and host networking stay up), then switch without a restart.
    bs.wait_for_dump(client, lambda d: d["selected"] == "focus", "focus still selected")
    relay.cut()
    out = {"cutBeforeSwitch": True}
    with online:
        for thread in (ACTIVE[0], ACTIVE[7], CHILD):
            latest = "steered: fresh " + thread
            ms, shown, first = first_display(client, thread, latest)
            seen, want, error = scroll_ten(client, state, thread, directory, f"offline-{thread}")
            out[thread] = {"firstDisplayMs": round(ms * 1000), "latestOnFirstDisplay": shown,
                           "firstEntries": first and first["timeline"]["entryCount"],
                           "turnsScrolled": seen, "of": want, "error": error}
            checks.check(f"offline.switch.{thread}", shown and seen == want and not error,
                         f"first display in {ms * 1000:.0f} ms with its latest reply "
                         f"{'drawn' if shown else 'missing'}; scrolled {seen}/{want} turns from "
                         f"disk{'' if not error else f'; error {error}'}")
    with ExitStack() as cold:
        client = start_app(cold)
        for thread in (ACTIVE[12], ACTIVE[0]):
            ms, shown, first = first_display(client, thread, "steered: fresh " + thread)
            seen, want, error = scroll_ten(client, state, thread, directory, f"cold-{thread}")
            out[f"cold-{thread}"] = {"firstDisplayMs": round(ms * 1000),
                                     "latestOnFirstDisplay": shown, "turnsScrolled": seen,
                                     "of": want, "error": error}
            checks.check(f"offline.cold-restart.{thread}", shown and seen == want and not error,
                         f"after a cold restart offline: first display in {ms * 1000:.0f} ms "
                         f"(latest {'drawn' if shown else 'missing'}); scrolled {seen}/{want} turns "
                         "without the server")
    report["offline"] = out
    relay.restore()


def phase_delayed(checks, report, start_app, relay, state, directory):
    relay.delay = 0.4
    out = {}
    with ExitStack() as delayed:
        client = start_app(delayed)
        client.call({"cmd": "select", "id": "focus"})
        bs.wait_for_dump(client, lambda d: d["selected"] == "focus", "focus again")
        # Rapid switches: no waiting between selections.
        for thread in (ACTIVE[3], ACTIVE[4], ACTIVE[5], CHILD, ACTIVE[6]):
            client.call({"cmd": "select", "id": thread})
        ms, shown, first = first_display(client, ACTIVE[9], "steered: fresh " + ACTIVE[9])
        wrong = [m for m in (first or {}).get("messages") or []
                 if any(f"{t} turn" in m for t in STREAMING if t != ACTIVE[9])]
        seen, want, error = scroll_ten(client, state, ACTIVE[9], directory, "delayed")
        out = {"firstDisplayMs": round(ms * 1000), "latestOnFirstDisplay": shown,
               "turnsScrolled": seen, "of": want, "foreignRows": len(wrong)}
        checks.check("delayed.rapid-switches", shown and not wrong and seen == want and not error,
                     f"after 5 rapid switches with {relay.delay * 1000:.0f} ms reply latency, "
                     f"{ACTIVE[9]} drew its latest reply in {ms * 1000:.0f} ms, no rows of other "
                     f"threads; scrolled {seen}/{want} turns")
        time.sleep(2.0)
        d = dump(client)
        checks.check("delayed.settled", d["selected"] == ACTIVE[9]
                     and d["timeline"]["synchronized"],
                     f"late replies left {d['selected']} selected and synchronized")
    report["delayed"] = out
    relay.delay = 0.0


def watch(client, directory, label, seconds, interval=0.12):
    """Frames and painted rows while nothing scrolls: every painted row must keep its Y."""
    frames = []
    deadline = time.monotonic() + seconds
    n = 0
    while time.monotonic() < deadline:
        f = frame(client, directory, f"{label}-{n:02}")
        frames.append((f, painted(client), dump(client)))
        n += 1
        time.sleep(interval)
    return frames


def compare(a, b):
    """Rows painted in both readouts and how far each moved."""
    if not a or not b:
        return None
    before = {r["key"]: r for r in a["rows"]}
    moved = []
    for r in b["rows"]:
        old = before.get(r["key"])
        if old is not None and abs(old["top"] - r["top"]) > 0.5:
            moved.append((r["key"], round(r["top"] - old["top"], 1), r["text"][:40]))
    keys = [r["key"] for r in b["rows"]]
    deltas = sorted({round(r["top"] - before[r["key"]]["top"], 1) for r in b["rows"]
                     if r["key"] in before})
    return {"moved": moved, "shared": len(set(before) & set(keys)), "deltas": deltas,
            "duplicates": len(keys) - len(set(keys))}


def uniform(c, expected):
    """True when every row painted in both readouts moved by `expected` points (or the
    readouts share no rows, which a page larger than the viewport can cause)."""
    return c is None or not c["deltas"] or c["deltas"] == [expected]


def stable_run(frames, label):
    """Shifts between consecutive frames of a still reader; blank frames; load-earlier rows."""
    shifts, blanks, controls, painted_moves = [], [], 0, []
    for (fa, pa, da), (fb, pb, db) in zip(frames, frames[1:]):
        s, share = shift(fa, fb)
        shifts.append((s, round(share, 2)))
        if fb.ink() < 0.5 * fa.ink():
            blanks.append(str(fb.path.name))
        c = compare(pa, pb)
        if c and (c["moved"] or c["duplicates"]):
            painted_moves.append(c)
    for _, p, _ in frames:
        if p and p.get("loadEarlierVisible"):
            controls += 1
    jumps = [s for s in shifts if s[0] not in (0, 0.0, None) and s[1] > 0.2]
    return {"label": label, "frames": len(frames), "jumps": jumps, "blankFrames": blanks,
            "loadEarlierFrames": controls, "paintedMoves": painted_moves[:5]}


def phase_scroll(checks, report, start_app, relay, state, directory):
    out = {}
    with ExitStack() as stack:
        client = start_app(stack)
        # Nick's case, as Nick opens it: from the device window (75 rows, so the long turn
        # starts above the window), after a restart.
        client.call({"cmd": "select", "id": "nick"})
        bs.wait_for_dump(client, lambda d: d["selected"] == "nick" and d["timeline"]
                         and d["timeline"]["synchronized"], "nick synchronized")
        client.call({"cmd": "select", "id": "focus"})
        bs.wait_for_dump(client, lambda d: d["selected"] == "focus", "focus")
        time.sleep(1.0)
        stack.close()
        client = start_app(stack)
        client.call({"cmd": "select", "id": "nick"})
        bs.wait_for_dump(client, lambda d: d["selected"] == "nick" and d["timeline"]
                         and d["timeline"]["synchronized"], "nick synchronized from disk")
        out["nickOpenEntries"] = dump(client)["timeline"]["entryCount"]
        time.sleep(1.5)
        base = frame(client, directory, "nick-bottom")
        base_painted = painted(client)
        settle = []
        steps = 0
        for step in range(60):
            pre = frame(client, directory, f"nick-up{step:02}-pre")
            pre_p = painted(client)
            scroll(client, 90)
            steps += 1
            post = frame(client, directory, f"nick-up{step:02}-post")
            post_p = painted(client)
            s, share = shift(pre, post)
            frames = [(post, post_p, None)] + watch(client, directory, f"nick-up{step:02}", 0.5)
            d = dump(client)
            settle.append({"scrolled": 90, "observedShift": s, "share": round(share, 2),
                           "entries": d["timeline"]["entryCount"],
                           "afterwards": stable_run(frames, f"nick-up{step:02}"),
                           "paintedShift": compare(pre_p, post_p),
                           "atTop": bool(post_p and post_p["topItem"] == 0
                                         and post_p["offsetInItem"] < 90)})
            if share < 0.05:
                break
            # Past the answer's top and the turn's start: Nick only scrolled a little.
            if (d.get("chatMetrics") or {}).get("scrollTopItem", 99) <= 1 and step > 8:
                break
        time.sleep(1.0)
        for _ in range(steps):
            scroll(client, -90)
            time.sleep(0.05)
        time.sleep(1.0)
        back = frame(client, directory, "nick-back")
        back_painted = painted(client)
        s_back, share_back = shift(base, back)
        out["nick"] = {"steps": settle, "backShift": s_back, "backShare": round(share_back, 2),
                       "backPainted": compare(base_painted, back_painted)}
        bad = [(i, st["observedShift"], st["afterwards"]["jumps"], st["afterwards"]["blankFrames"])
               for i, st in enumerate(settle)
               if st["afterwards"]["jumps"] or st["afterwards"]["blankFrames"]
               or st["afterwards"]["paintedMoves"]
               or not (uniform(st["paintedShift"], st["scrolled"])
                       or st["atTop"])]
        controls = sum(st["afterwards"]["loadEarlierFrames"] for st in settle)
        nick_unmeasured = sum(st["paintedShift"] is None for st in settle)
        checks.check("scroll.nick.slightly-up", not bad and not controls and not nick_unmeasured,
                     f"{len(settle)} steps of 90 pt up through the 119-item turn "
                     f"(entries {settle[0]['entries']}->{settle[-1]['entries']}): off steps "
                     f"{bad[:6]}, load-earlier frames {controls}"
                     + (f"; UNMEASURED: no painted readout on {nick_unmeasured} steps"
                        if nick_unmeasured else ""))
        checks.check("scroll.nick.back", s_back in (0, 0.0) and share_back > 0.9,
                     f"scrolling back down returns the same pixels (shift {s_back}, "
                     f"{share_back:.0%} rows identical)")

        # The long thread: four or more delayed older pages.
        relay.delay = 0.6
        client.call({"cmd": "select", "id": "pager"})
        bs.wait_for_dump(client, lambda d: d["selected"] == "pager" and d["timeline"]
                         and d["timeline"]["synchronized"], "pager synchronized")
        time.sleep(1.5)
        requests_before = len(relay.history_requests)
        pages = []
        prev_f = frame(client, directory, "pager-00")
        prev_p = painted(client)
        for step in range(1, 400):
            d0 = dump(client)
            scroll(client, 400)
            f = frame(client, directory, f"pager-{step:02}")
            p = painted(client)
            s, share = shift(prev_f, f)
            d = dump(client)
            pages.append({"step": step, "shift": s, "share": round(share, 2),
                          "entries": d["timeline"]["entryCount"], "ink": round(f.ink(), 2),
                          "requests": len(relay.history_requests) - requests_before,
                          "painted": compare(prev_p, p),
                          "loadEarlier": bool(p and p.get("loadEarlierVisible")),
                          "atTop": (d.get("chatMetrics") or {}).get("scrollTopItem") == 0})
            prev_f, prev_p = f, p
            # A still reader: any frame that moves on its own is a jump.
            # The thread's first prompt is painted at the top: every page has arrived.
            if p and p["rows"] and p["rows"][0]["text"].startswith("pager turn 01:"):
                break
            time.sleep(0.25)
        frames = watch(client, directory, "pager-settle", 2.0)
        crossed = len(relay.history_requests) - requests_before
        moves = [p for p in pages if not p["atTop"] and not uniform(p["painted"], 400.0)]
        blanks = [p["step"] for p in pages if p["ink"] < 0.15]
        dupes = [p["step"] for p in pages if p["painted"] and p["painted"]["duplicates"]]
        # At the list's top (the load-earlier row) before the last page was asked for: the
        # reader waited on a page. Both builds report `scrollTopItem`.
        reached_top = [p["step"] for p in pages
                       if p["loadEarlier"] or (p["atTop"] and p["requests"] < crossed)]
        unmeasured = [p["step"] for p in pages if p["painted"] is None]
        out["pager"] = {"pages": pages, "serverPages": crossed,
                        "settle": stable_run(frames, "pager-settle")}
        checks.check("scroll.pager.pages", crossed >= 4,
                     f"crossed {crossed} delayed server pages ({relay.delay * 1000:.0f} ms each)")
        checks.check("scroll.pager.stable", not moves and not blanks and not dupes
                     and not unmeasured,
                     f"every 400 pt step moved every painted row by exactly 400 pt "
                     f"({len(pages)} steps; off: {[(p['step'], p['painted']['deltas']) for p in moves][:6]}); "
                     f"blank frames {blanks}; duplicate rows {dupes}"
                     + (f"; UNMEASURED: no painted readout on {len(unmeasured)} steps"
                        if unmeasured else ""))
        checks.check("scroll.pager.prefetch", not reached_top,
                     f"the reader never reached the load-earlier row while pages were asked "
                     f"for ahead (frames showing it: {reached_top})")
        relay.delay = 0.0
    report["scroll"] = out


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("app", type=Path)
    parser.add_argument("server", type=Path, help="the replay_server example")
    parser.add_argument("--phases", default="depth,offline,delayed,scroll")
    parser.add_argument("--expect-baseline", action="store_true")
    args = parser.parse_args()
    directory = Path(tempfile.mkdtemp(prefix="gpui-history-window-", dir="/tmp"))
    print(f"Proof directory: {directory}", flush=True)
    prove(args.app.resolve(), args.server.resolve(), directory, set(args.phases.split(",")),
          args.expect_baseline)
