#!/usr/bin/env python3
"""Run a play's command and, when it ends badly without writing its result, say why.

docs/reference/development-containers.md#when-a-play-cannot-say-why-it-ended. Every run of instance-container.yml writes `result.json` in
the run folder, and the Gateway reads the code and the detail of a failure from it. The play's own `rescue` writes it for a failed task.
An unreachable host is no failed task: nothing rescues it, Ansible ends with exit 4, and a swamp step that exits nonzero keeps no
output, so the Gateway could only say that the result could not be read. A step that runs the play calls it through this program:

    python -I play_record.py [--] COMMAND [ARGUMENT...]

The command's output goes through unchanged, as it is written, and its exit code is this program's. After a nonzero exit of
instance-container.yml that left no failure in `result.json`, this program writes one: `instance.host_unavailable` and the
unreachable message for exit 4, the time limit and the last task for the `timeout` exit 124, and the last task and the end of the
output for any other. A result without a failure (an earlier step's, or the checkpoint a passed phase of this play wrote) is kept for
its other fields, but a failure, the play's own or one that no step rewrote, is left as it is. When the run folder holds `failed.json`, the
deployment already failed and the play is a step of its restore: the failure keeps its code and detail, and this program's text goes
under `restore_failure`, as the play's own rescue does; a failure the play wrote itself in that step becomes that text. It writes nothing for another play, and nothing when ORBIT_RUN, the run
folder, is not set.
"""

from __future__ import annotations

import json
import os
import re
import signal
import subprocess
import sys
import threading
from pathlib import Path

# The play that follows the run folder's result protocol.
RESULT_PLAYBOOK = "instance-container.yml"
UNREACHABLE = 4
TIMED_OUT = 124
# The Gateway keeps a failure detail of a few hundred bytes and redacts it again; this stays within it.
DETAIL_LIMIT = 500
# The part of each stream kept for the detail.
KEPT_BYTES = 256 * 1024


def clean(value: object, limit: int = DETAIL_LIMIT) -> str:
    """One line of text without control characters, cut to the limit."""
    text = " ".join("".join(c if c.isprintable() else " " for c in str(value)).split())
    return text if len(text) <= limit else text[: limit - 1] + "…"


def last_task(output: str) -> str | None:
    """The name of the last task that started, from the play's `TASK [name] ****` banners."""
    names = re.findall(r"^TASK \[(.*?)\] \*", output, re.M)
    return names[-1] if names else None


BLOCK_INDICATOR = re.compile(r"^[|>][+-]?[0-9]?[+-]?$")


def message_of(body: str) -> str | None:
    """The `msg` of one result, in either result format. In YAML it is a plain, quoted or block scalar (`|-`, `>-`...), and its lines
    after the first are the ones indented deeper than the key."""
    quoted = re.search(r'"msg":\s*"((?:[^"\\]|\\.)*)"', body)
    if quoted:
        try:
            return clean(json.loads('"' + quoted.group(1) + '"'), 300)
        except ValueError:
            return clean(quoted.group(1), 300)
    lines = body.splitlines()
    for index, line in enumerate(lines):
        key = re.match(r"^(\s*)msg:\s*(.*)$", line)
        if not key:
            continue
        indent, value = len(key.group(1)), key.group(2).strip()
        rest = []
        for following in lines[index + 1:]:
            if following.strip() and len(following) - len(following.lstrip()) <= indent:
                break
            rest.append(following.strip())
        text = " ".join(part for part in [value] + rest if part)
        if BLOCK_INDICATOR.match(value):
            text = " ".join(part for part in rest if part)
        elif value[:1] == "'" and text.endswith("'") and len(text) > 1:
            text = text[1:-1].replace("''", "'")
        elif value[:1] == '"' and text.endswith('"') and len(text) > 1:
            text = text[1:-1].replace('\\"', '"')
        return clean(text, 300)
    return None


def result_of(output: str, marker: str) -> tuple[str, str] | None:
    """The host and the message of the last result of a kind: `fatal: [host]: UNREACHABLE! => ...` or `FAILED! => ...`."""
    found = None
    for match in re.finditer(rf"^fatal: \[(.*?)\]: {marker}! =>(.*?)(?=^\S|\Z)", output, re.M | re.S):
        found = (match.group(1), message_of(match.group(2)) or "no message")
    return found


def unreachable(output: str) -> tuple[str, str] | None:
    """The host and the message of the last unreachable result."""
    return result_of(output, "UNREACHABLE")


def failed(output: str) -> tuple[str, str] | None:
    """The host and the message of the last failed result."""
    return result_of(output, "FAILED")


def detail(command: list[str], code: int, output: str, errors: str) -> dict[str, str]:
    """The failure result of a play that ended with `code` and wrote none."""
    task = last_task(output)
    where = f' at the task "{task}"' if task else ""
    if code == UNREACHABLE:
        host, message = unreachable(output + errors) or ("the Node", "no message")
        return {"error_code": "instance.host_unavailable", "detail": clean(f"Ansible could not reach {host} (exit {code}){where}: {message}")}
    if code == TIMED_OUT:
        return {"detail": clean(f"The play was stopped at its time limit{where}.")}
    host, message = failed(output + errors) or (None, (errors.strip().splitlines()[-1:] or output.strip().splitlines()[-1:] or ["no output"])[0])
    return {"detail": clean(f"Ansible exited {code}{where}{f' on {host}' if host else ''} without writing a result: {message}")}


def snapshot(path: Path) -> tuple[int, int, int] | None:
    """What a file is, for telling whether a run changed it: its inode, its mtime in nanoseconds and its size; None when it is absent."""
    try:
        info = path.stat()
    except FileNotFoundError:
        return None
    return (info.st_ino, info.st_mtime_ns, info.st_size)


def load(path: Path) -> dict[str, object] | None:
    """A JSON object from a file, or None for no file, no object or a file that is not JSON."""
    try:
        loaded = json.loads(path.read_text())
    except (OSError, ValueError):
        return None
    return loaded if isinstance(loaded, dict) else None


def record(command: list[str], code: int, output: str, errors: str, before: tuple[int, int, int] | None) -> bool:
    """Writes the missing result of the play; whether it did. `before` is the snapshot of result.json taken before the play started: the
    play wrote result.json during the run only if the file is another file or has other bytes now, however recently the file before it
    was written. What the play wrote is its failure only when it holds a code; a result without one is the checkpoint of a phase that
    passed before the play ended badly, and the failure is added to it."""
    folder = os.environ.get("ORBIT_RUN", "")
    if code == 0 or not folder or not any(os.path.basename(argument) == RESULT_PLAYBOOK for argument in command):
        return False
    run = Path(folder)
    result = run / "result.json"
    if not run.is_dir():
        return False
    changed = snapshot(result) != before
    current = load(result) or {}
    original = load(run / "failed.json")
    if original is not None:
        # A step of the restore after a failed deployment: the deployment's own failure stays the run's result, with its receipts.
        if "restore_failure" in current:
            # The play's own rescue already added its text to the deployment's failure.
            return False
        if changed and isinstance(current.get("error_code"), str):
            # The play's own failure in a restore step is the restore's text, never the run's code.
            reason = current.get("detail") or current["error_code"]
        else:
            reason = detail(command, code, output, errors)["detail"]
        # A receipt of an order this play signed joins a failure that had none, as "Start on the old seed" does on its success.
        receipts = {key: current[key] for key in ("executor", "wake") if key in current} if changed and "executor" not in original else {}
        content = {**original, **receipts, "restore_failure": clean(reason)}
    elif isinstance(current.get("error_code"), str):
        # The play's own failure, or a failure that no step rewrote. An unchanged one ended the chain of steps that read it, so it is
        # this play's own, written with the bytes that were there (Ansible's `copy` rewrites nothing for identical bytes), or the
        # failure that an always-run step must leave as it is.
        return False
    else:
        # A result without a failure: an earlier step's, or a checkpoint this play wrote as a phase passed. Its other fields (the phases
        # that passed, the receipts) stay; its detail is never this run's failure.
        content = {key: value for key, value in current.items() if key != "detail"} | detail(command, code, output, errors)
    temporary = run / f".result.json.{os.getpid()}"
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as handle:
        json.dump(content, handle)
    os.replace(temporary, result)
    return True


def pump(stream, sink, kept: list[bytes]) -> None:
    """Pass a stream through as it is written and keep its end."""
    size = 0
    for chunk in iter(lambda: stream.read1(8192), b""):
        sink.write(chunk)
        sink.flush()
        kept.append(chunk)
        size += len(chunk)
        while size > KEPT_BYTES and len(kept) > 1:
            size -= len(kept.pop(0))


def main(argv: list[str]) -> int:
    command = argv[1:]
    if command[:1] == ["--"]:
        command = command[1:]
    if not command:
        print("usage: play_record.py [--] COMMAND [ARGUMENT...]", file=sys.stderr)
        return 2
    # Taken before the play starts: a result of the step before, written a moment ago, is not this run's.
    folder = os.environ.get("ORBIT_RUN", "")
    before = snapshot(Path(folder) / "result.json") if folder else None
    # Unbuffered, so that a play stopped by its time limit has already written the task it was in.
    child = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env={**os.environ, "PYTHONUNBUFFERED": "1"})
    for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(number, lambda signum, frame: child.send_signal(signum))
    out: list[bytes] = []
    err: list[bytes] = []
    threads = [threading.Thread(target=pump, args=(child.stdout, sys.stdout.buffer, out)),
               threading.Thread(target=pump, args=(child.stderr, sys.stderr.buffer, err))]
    for thread in threads:
        thread.start()
    code = child.wait()
    for thread in threads:
        thread.join()
    code = code if code >= 0 else 128 - code
    try:
        record(command, code, b"".join(out).decode(errors="replace"), b"".join(err).decode(errors="replace"), before)
    except Exception:  # noqa: BLE001 - recording must never hide the play's own exit
        pass

    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv))
