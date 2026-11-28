"""Read a known thread through the canary's installed CLI without logging its contents.

With a third argument, the Conn Server user, a probe started as root runs again as that user: Ansible then becomes root, not an
unprivileged user, so the Node needs no ACL tools to hand its temporary files over.
"""
import json
import os
import pwd
import subprocess
import sys
from pathlib import Path
from urllib.parse import urlsplit


def probe(binary, port):
    fixture = json.loads((Path.home() / ".config/orbit/conn-canary.json").read_text())
    state = Path(fixture["state_dir"])
    thread = fixture["thread_id"]
    if not state.is_absolute() or not isinstance(thread, str) or not thread or thread.startswith("-"):
        raise ValueError("Invalid canary fixture")
    runtime = json.loads((state / "server-runtime.json").read_text())
    origin = urlsplit(runtime["origin"])
    if origin.scheme != "http" or origin.hostname not in ("127.0.0.1", "::1", "localhost") or origin.port != port:
        raise ValueError("Unexpected server address")
    result = subprocess.run([binary, "thread", "show", thread, "--state-dir", str(state),
                             "--messages", "1", "--json"], capture_output=True, check=True, timeout=30)
    if json.loads(result.stdout)["thread"]["threadId"] != thread:
        raise ValueError("Unexpected thread")


def as_user(name, binary, port):
    """Run this probe again as `name`, from stdin, so that user never needs to read Ansible's root-owned copy."""
    account = pwd.getpwnam(name)
    env = {"HOME": account.pw_dir, "USER": name, "LOGNAME": name, "PATH": "/usr/local/bin:/usr/bin:/bin"}
    subprocess.run([sys.executable, "-", binary, str(port)], input=Path(__file__).read_bytes(), env=env, cwd=account.pw_dir,
                   user=account.pw_uid, group=account.pw_gid, extra_groups=[], capture_output=True, check=True, timeout=45)


if __name__ == "__main__":
    try:
        if len(sys.argv) > 3 and os.geteuid() != pwd.getpwnam(sys.argv[3]).pw_uid:
            as_user(sys.argv[3], sys.argv[1], int(sys.argv[2]))
        else:
            probe(sys.argv[1], int(sys.argv[2]))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        sys.exit("conn_server.canary_thread_unreadable")
