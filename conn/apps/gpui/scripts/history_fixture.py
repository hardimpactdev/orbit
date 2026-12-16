"""Synthetic history fixture for `history-window.py`: threads with many turns, tool rows and long
Markdown replies, built through a disposable `replay_server` and then expanded in its stopped
state database.

The fake provider answers each prompt with `echo: <prompt>`. A turn the fixture expands keeps
its prompt, gains completed `command_execution` rows (collapsed tool calls) and assistant updates
between them, and ends on its own answer, which may be replaced by long Markdown. The rows are
cloned from the fake provider's own rows, at the server's ordinals (`run * 1_000_000 + n`),
while the server is stopped; nothing outside the proof's temp directory is touched.
"""
import json
import sqlite3
import time

TOOLS_PER_TURN = 9


def long_markdown(label, chars):
    """Markdown of about `chars` characters with headings, tables, lists and paragraphs."""
    parts = [f"## {label}\n\nThis answer covers what changed, why, and how it was checked.\n"]
    n = 0
    while sum(map(len, parts)) < chars:
        n += 1
        parts.append(
            f"\n### Part {n}\n\n"
            f"Paragraph {n} of {label}: the history window keeps whole turns on the device so a "
            "thread opens on its latest conversation without waiting for the server, and older "
            "pages arrive above the reader without moving the line being read.\n\n"
            f"| Step | Owner | Result |\n| --- | --- | --- |\n"
            f"| read {n}a | device | ten turns |\n| read {n}b | server | older page |\n\n"
            f"- first point of part {n}, with `inline code` and **bold** text\n"
            f"- second point of part {n}\n  - a nested detail under part {n}\n"
            f"1. ordered item {n}.1\n2. ordered item {n}.2\n")
    text = "".join(parts)
    return text[:chars].rstrip() + f"\n\nEnd of {label}."


def _row(db, thread, kind, ident):
    found = db.execute("SELECT first_seq, seq, ordinal, body FROM entities WHERE thread_id=? AND "
                       "kind=? AND id=?", (thread, kind, ident)).fetchone()
    return found and (found[0], found[1], found[2], json.loads(found[3]))


def _put(db, thread, kind, ident, seq, ordinal, body):
    db.execute("INSERT OR REPLACE INTO entities(thread_id, kind, id, first_seq, seq, ordinal, body) "
               "VALUES (?,?,?,?,?,?,?)", (thread, kind, ident, seq, seq, ordinal,
                                          json.dumps(body, separators=(",", ":"))))


def expand_turn(db, thread, run_ordinal, middle, answer=None, delegated=False):
    """Rewrites run `run_ordinal` of `thread` as prompt, `middle`, answer, checkpoint.

    `middle` lists ("tool", count) and ("update", text) steps. Returns the item count.
    """
    run = f"run:{thread}:{run_ordinal}"
    items = [(i, json.loads(b), s) for i, b, s in db.execute(
        "SELECT id, body, seq FROM entities WHERE thread_id=? AND kind='turnItems' AND "
        "json_extract(body,'$.runId')=? ORDER BY ordinal", (thread, run))]
    user = next(b for _, b, _ in items if b["type"] == "user_message")
    final = next(b for _, b, _ in reversed(items) if b["type"] == "assistant_message")
    tail = [b for _, b, _ in items if b["type"] not in ("user_message", "assistant_message")]
    seq = next(s for i, _, s in items if i == user["id"])
    base = run_ordinal * 1_000_000
    for ident, _, _ in items:
        db.execute("DELETE FROM entities WHERE thread_id=? AND kind='turnItems' AND id=?",
                   (thread, ident))
    ordinal = base + 1
    if delegated:
        user.update(createdBy="agent", creationSource="provider")
        message = _row(db, thread, "messages", user["messageId"])
        if message:
            message[3].update(createdBy="agent", creationSource="provider")
            _put(db, thread, "messages", user["messageId"], message[1], None, message[3])
    _put(db, thread, "turnItems", user["id"], seq, ordinal, dict(user, ordinal=ordinal))
    count = 1
    common = {k: final[k] for k in ("threadId", "runId", "providerThreadId", "providerTurnId",
                                    "startedAt", "completedAt", "updatedAt")}
    tool = 0
    update = 0
    for step, value in middle:
        if step == "tool":
            for _ in range(value):
                tool += 1
                ordinal += 1
                ident = f"turn-item:tool:{run}:{tool}"
                _put(db, thread, "turnItems", ident, seq, ordinal, dict(
                    common, id=ident, nodeId=None, nativeItemRef=None, parentItemId=None,
                    ordinal=ordinal, status="completed", title=None, type="command_execution",
                    input=f"rg -n 'history_window_{tool}' crates/ --glob '*.rs'"))
                count += 1
        else:
            update += 1
            ordinal += 1
            ident = f"turn-item:update:{run}:{update}"
            message_id = f"message:{run}:update:{update}"
            _put(db, thread, "messages", message_id, seq, None, dict(
                createdBy="agent", creationSource="provider", id=message_id, threadId=thread,
                runId=run, nodeId=None, role="assistant", text=value, attachments=[],
                streaming=False, createdAt=final["startedAt"], updatedAt=final["updatedAt"]))
            _put(db, thread, "turnItems", ident, seq, ordinal, dict(
                common, id=ident, nodeId=None, nativeItemRef=None, parentItemId=None,
                ordinal=ordinal, status="completed", title=None, type="assistant_message",
                messageId=message_id, text=value, streaming=False))
            count += 1
    ordinal += 1
    if answer is not None:
        final["text"] = answer
        message = _row(db, thread, "messages", final["messageId"])
        if message:
            message[3]["text"] = answer
            _put(db, thread, "messages", final["messageId"], message[1], None, message[3])
    _put(db, thread, "turnItems", final["id"], seq, ordinal, dict(final, ordinal=ordinal))
    count += 1
    for body in tail:
        ordinal += 1
        _put(db, thread, "turnItems", body["id"], seq, ordinal, dict(body, ordinal=ordinal))
        count += 1
    return count


def nick_turn():
    """Nick's one-turn case: 119 items, prompt at 0, updates at 1, 56 and 100, the answer at 117
    (about 4,931 characters), the checkpoint at 118, collapsed tools everywhere else."""
    return [("update", "I'll start by reading the history paths."), ("tool", 54),
            ("update", "The device window and the server page differ; checking both."),
            ("tool", 43), ("update", "Now verifying how the list anchors while pages arrive."),
            ("tool", 16)]


def wait_run(state, run, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with sqlite3.connect((state / "engine.sqlite").as_uri() + "?mode=ro", uri=True) as db:
                row = db.execute("SELECT json_extract(body,'$.status') FROM entities WHERE "
                                 "kind='runs' AND id=?", (run,)).fetchone()
        except sqlite3.OperationalError:
            row = None
        if row and row[0] in ("completed", "failed", "interrupted"):
            return row[0]
        time.sleep(0.02)
    raise RuntimeError(f"Timed out waiting for {run}")
