"""Read a known thread through the canary's installed CLI without logging its contents.

With a third argument, the Conn Server user, a probe started as root runs again as that user: Ansible then becomes root, not an
unprivileged user, so the Node needs no ACL tools to hand its temporary files over. A fourth argument names the address the server
listens on besides loopback, the unit's `--host` on Linux, which `server-runtime.json` records as its origin.
"""
import json
import os
import pwd
import subprocess
import sys
from pathlib import Path
from urllib.parse import urlsplit


LOOPBACK = ("127.0.0.1", "::1", "localhost")


def probe(binary, port, host=None):
    fixture = json.loads((Path.home() / ".config/orbit/conn-canary.json").read_text())
    state = Path(fixture["state_dir"])
    thread = fixture["thread_id"]
    if not state.is_absolute() or not isinstance(thread, str) or not thread or thread.startswith("-"):
        raise ValueError("Invalid canary fixture")
    runtime = json.loads((state / "server-runtime.json").read_text())
    origin = urlsplit(runtime["origin"])
    if origin.scheme != "http" or origin.hostname not in (*LOOPBACK, *([host] if host else [])) or origin.port != port:
        raise ValueError("Unexpected server address")
    result = subprocess.run([binary, "thread", "show", thread, "--state-dir", str(state),
                             "--messages", "1", "--json"], capture_output=True, check=True, timeout=30)
    if json.loads(result.stdout)["thread"]["threadId"] != thread:
        raise ValueError("Unexpected thread")


def as_user(name, binary, port, host):
    """Run this probe again as `name`, from stdin, so that user never needs to read Ansible's root-owned copy."""
    account = pwd.getpwnam(name)
    env = {"HOME": account.pw_dir, "USER": name, "LOGNAME": name, "PATH": "/usr/local/bin:/usr/bin:/bin"}
    subprocess.run([sys.executable, "-", binary, str(port), name, host], input=Path(__file__).read_bytes(), env=env, cwd=account.pw_dir,
                   user=account.pw_uid, group=account.pw_gid, extra_groups=[], capture_output=True, check=True, timeout=45)


if __name__ == "__main__":
    try:
        if len(sys.argv) > 3 and os.geteuid() != pwd.getpwnam(sys.argv[3]).pw_uid:
            as_user(sys.argv[3], sys.argv[1], int(sys.argv[2]), sys.argv[4] if len(sys.argv) > 4 else "")
        else:
            probe(sys.argv[1], int(sys.argv[2]), sys.argv[4] if len(sys.argv) > 4 else None)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        sys.exit("conn_server.canary_thread_unreadable")
