"""Run inside a switched Linux app guest after the publisher has verified the fleet."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys

ROOT = Path("/opt/orbit-agent")
STATE = Path("/var/lib/orbit/agent")
BUILD = re.compile("[0-9a-f]{12}")
LIMIT = 5


@contextmanager
def directory(name, parent=None):
    fd = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def build(root_fd, name):
    """Identify a complete build without traversing links, including bin itself."""
    if not BUILD.fullmatch(name):
        return None
    try:
        with directory(name, root_fd) as folder, directory("bin", folder) as binary:
            info = os.fstat(folder)
            exe = os.stat("orbit-agent", dir_fd=binary, follow_symlinks=False)
    except (FileNotFoundError, NotADirectoryError):
        return None
    if stat.S_ISREG(exe.st_mode) and exe.st_size and exe.st_mode & 0o111:
        # Removing another hard link changes ctime without changing this executable.
        return info.st_mtime_ns, info.st_ino, exe.st_ino, exe.st_mtime_ns
    return None


def installer_targets(state):
    # The last swap receipt and every outstanding plan, including an interrupted swap.
    try:
        if not stat.S_ISDIR(state.lstat().st_mode):
            raise ValueError
        names = os.listdir(state)
    except FileNotFoundError:
        return
    for name in names:
        if not re.fullmatch(r"agent-install(?:-plan(?:-[^/]+)?)?\.json", name):
            continue
        path = state / name
        if not stat.S_ISREG(path.lstat().st_mode):
            raise ValueError
        with open(path, opener=lambda p, flags: os.open(p, flags | os.O_NOFOLLOW)) as src:
            record = json.load(src)
        versions = [record["version"], record["previous"]]
        if record.get("recovery_version") is not None:
            versions.append(record["recovery_version"])
        for version in versions:
            if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9.+_-]{0,63}", version):
                raise ValueError
            yield version


def running(root, proc, main_pid):
    # Include draining proxy children and other surviving executables, not just MainPID.
    found = False
    for pid in proc.iterdir():
        if not pid.name.isdecimal():
            continue
        try:
            target = Path(os.readlink(pid / "exe").removesuffix(" (deleted)"))
        except (FileNotFoundError, ProcessLookupError):
            # A vanished process or zombie no longer executes a build.
            try:
                status = (pid / "stat").read_bytes()
            except (FileNotFoundError, ProcessLookupError):
                if not pid.exists():
                    continue
                raise
            if status.rsplit(b") ", 1)[-1].startswith((b"Z ", b"X ")):
                continue
            raise
        if not target.is_absolute():
            raise ValueError
        if target.is_relative_to(root):
            version, *rest = target.relative_to(root).parts
            if not BUILD.fullmatch(version):
                raise ValueError
            if pid.name == main_pid and rest == ["bin", "orbit-agent"]:
                found = True
            yield version
    if not found:
        raise ValueError


def prune(new, previous, root=ROOT, state=STATE, proc=Path("/proc")):
    try:
        fd = os.open(root, os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return
    try:
        builds = {name: info for name in os.listdir(fd) if (info := build(fd, name))}
        if len(builds) <= LIMIT:
            return

        # A proxy can outlive the main process. Require the unit's own PID on every scan.
        main_pid = subprocess.check_output(
            ["systemctl", "show", "-p", "MainPID", "--value", "orbit-agent.service"],
            text=True, timeout=5, stderr=subprocess.DEVNULL).strip()
        if not main_pid.isdecimal() or int(main_pid) == 0:
            raise ValueError

        def protections():
            keep = {new, previous}
            for link in ("current", "previous", "rollback", "recovery", ".current.new"):
                try:
                    value = os.readlink(link, dir_fd=fd)
                except FileNotFoundError:
                    if link == "current":
                        raise
                    continue
                keep.add(value)
            if any(not build(fd, name) for name in keep):
                raise ValueError
            keep.update(installer_targets(state))
            keep.update(running(root, proc, main_pid))
            return keep

        keep = protections()
        newest = sorted(builds.keys() - keep, key=lambda n: (-builds[n][0], n))
        places = max(0, LIMIT - len(keep & builds.keys()))
        for name in reversed(newest[places:]):
            if name in protections() or build(fd, name) != builds[name]:
                continue
            # Linux's fd-based rmtree checks directory identity and never descends into links.
            shutil.rmtree(name, dir_fd=fd)
    finally:
        os.close(fd)


if __name__ == "__main__":
    try:
        prune(*sys.argv[1:3])
    except Exception:
        sys.exit("guest agent cleanup incomplete")
