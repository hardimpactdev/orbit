#!/usr/bin/env python3
"""Run a play's command and, when it ends badly without writing its result, say why.

docs/reference/development-containers.md#when-a-play-cannot-say-why-it-ended. Every run of instance-container.yml writes `result.json` in
the run folder, and the Gateway reads the code and the detail of a failure from it. The play's own `rescue` writes it for a failed task.
An unreachable host is no failed task: nothing rescues it, Ansible ends with exit 4, and a swamp step that exits nonzero keeps no
output, so the Gateway could only say that the result could not be read. A step that runs the play calls it through this program:

    python -I play_record.py [--] COMMAND [ARGUMENT...]

The command's output goes through unchanged, as it is written, and its exit code is this program's. After a nonzero exit of
instance-container.yml that left no `result.json` written during the run, this program writes one: `instance.host_unavailable` and the
unreachable message for exit 4, the time limit and the last task for the `timeout` exit 124, and the last task and the end of the
output for any other. A result of an earlier step is kept for its other fields. It writes nothing for another play, and nothing when
ORBIT_RUN, the run folder, is not set.
"""

from __future__ import annotations

import json
import os
import re
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

# The play that follows the run folder's result protocol.
RESULT_PLAYBOOK = "instance-container.yml"
UNREACHABLE = 4
TIMED_OUT = 124
# The Gateway keeps a failure detail of a few hundred bytes and redacts it again; this stays within it.
DETAIL_LIMIT = 500
# The part of each stream kept for the detail.
KEPT_BYTES = 256 * 1024
# A result written during the run is no older than the run: a file's clock is coarser than this program's.
CLOCK_SLACK = 2.0


def clean(value: object, limit: int = DETAIL_LIMIT) -> str:
    """One line of text without control characters, cut to the limit."""
    text = " ".join("".join(c if c.isprintable() else " " for c in str(value)).split())
    return text if len(text) <= limit else text[: limit - 1] + "…"


def last_task(output: str) -> str | None:
    """The name of the last task that started, from the play's `TASK [name] ****` banners."""
    names = re.findall(r"^TASK \[(.*?)\] \*", output, re.M)
    return names[-1] if names else None


def unreachable(output: str) -> tuple[str, str] | None:
    """The host and the message of the last unreachable result: `fatal: [host]: UNREACHABLE! => ...` in either result format."""
    found = None
    for match in re.finditer(r"^fatal: \[(.*?)\]: UNREACHABLE! =>(.*?)(?=^\S|\Z)", output, re.M | re.S):
        body = match.group(2)
        message = re.search(r'"msg":\s*"((?:[^"\\]|\\.)*)"', body) or re.search(r"^\s*msg:\s*['\"]?(.*?)['\"]?\s*$", body, re.M)
        found = (match.group(1), clean(message.group(1), 300) if message else "no message")
    return found


def failed(output: str) -> tuple[str, str] | None:
    """The host and the message of the last failed result: `fatal: [host]: FAILED! => ...` in either result format."""
    found = None
    for match in re.finditer(r"^fatal: \[(.*?)\]: FAILED! =>(.*?)(?=^\S|\Z)", output, re.M | re.S):
        body = match.group(2)
        message = re.search(r'"msg":\s*"((?:[^"\\]|\\.)*)"', body) or re.search(r"^\s*msg:\s*['\"]?(.*?)['\"]?\s*$", body, re.M)
        found = (match.group(1), clean(message.group(1), 300) if message else "no message")
    return found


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


def record(command: list[str], code: int, output: str, errors: str, started: float) -> bool:
    """Writes the missing result of the play; whether it did."""
    folder = os.environ.get("ORBIT_RUN", "")
    if code == 0 or not folder or not any(os.path.basename(argument) == RESULT_PLAYBOOK for argument in command):
        return False
    run = Path(folder)
    result = run / "result.json"
    earlier: dict[str, object] = {}
    try:
        if result.stat().st_mtime >= started - CLOCK_SLACK:
            return False
        loaded = json.loads(result.read_text())
        earlier = loaded if isinstance(loaded, dict) else {}
    except FileNotFoundError:
        pass
    except (OSError, ValueError):
        earlier = {}
    if not run.is_dir():
        return False
    # An earlier step's fields stay (the phases that passed); its code and detail are its own, never this run's.
    content = {key: value for key, value in earlier.items() if key not in ("error_code", "detail")} | detail(command, code, output, errors)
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
    started = time.time()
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
        record(command, code, b"".join(out).decode(errors="replace"), b"".join(err).decode(errors="replace"), started)
    except Exception:  # noqa: BLE001 - recording must never hide the play's own exit
        pass

    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv))
