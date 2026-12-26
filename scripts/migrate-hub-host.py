#!/usr/bin/env python3
"""Move a live Linux Hub host from its `gateway` names to its `hub` names.

    ORBIT_NAME_PREFIX=<prefix> migrate-hub-host.py [--check]

Run it as root on the Hub host, once the Hub and every Agent run a build that knows both names and the Hub's own build
names itself `orbit-hub`. Use --check first. `<prefix>` is `orbit` by default. What moves:

    /var/lib/<prefix>/gateway.db             /var/lib/<prefix>/hub.db   (gateway.db stays as a link to it)
    /etc/<prefix>/gateway.env                /etc/<prefix>/hub.env
    /etc/<prefix>/ssh/gateway{,.pub}         /etc/<prefix>/ssh/hub{,.pub}
    /etc/systemd/system/<prefix>-gateway.service  <prefix>-hub.service, with its drop-ins
    /opt/<prefix>-gateway/<serving release>  /opt/<prefix>-hub/<serving release>, and its `current`

Before anything changes it checks the whole host: the serving build must name itself `orbit-hub`, no release may be in
progress, and `gateway.db` and `hub.db` may not compete. It then stops the Hub, moves it and starts it under its new
unit. When that unit does not serve the same commit, the old one gets its database back and serves again.

It is safe to run again: a run that was cut off continues, and a migrated host stays as it is. The old unit, environment
and retained releases stay in place, so the Hub can still roll back to a release in `/opt/<prefix>-gateway`.
"""

import argparse
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
from urllib.parse import quote
import urllib.request

DEFAULT_PREFIX = "orbit"
PREFIX = re.compile(r"[a-z][a-z0-9-]{0,25}")  # orbit_proto::is_name_prefix
# The Hub's own settings, read as ORBIT_HUB_<name> and then ORBIT_GATEWAY_<name>. Any other name stays as it is.
SETTINGS = ("HOSTS", "LABEL", "RELEASE_CHECK", "RELEASE_KEEP", "RELEASE_REPOSITORY", "RELEASE_URL")
ASSIGNMENT = re.compile(r"\s*([A-Za-z_][A-Za-z0-9_]*)=(.*)", re.DOTALL)
UNITS = "/etc/systemd/system"
# The old unit's drop-in: it never runs beside the Hub's, and after a rollback it settles the Hub's release journal.
ROLLBACK_DROPIN = "50-hub-migration.conf"
HEALTH_WINDOW = 3


class Refused(Exception):
    """Why the host cannot move. Never holds a secret."""


def say(message):
    # The Hub is down while this runs, so a lost terminal must not end the move halfway.
    with contextlib.suppress(OSError, ValueError):
        print(message, flush=True)


def ensure(condition, message):
    if not condition:
        raise Refused(message)


def sha256(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def sync(folder):
    descriptor = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def write(path, data, mode, owner):
    """Publish `data` at `path` in one rename, never readable by more than `mode` allows."""
    descriptor, temporary = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    try:
        with os.fdopen(descriptor, "wb") as file:
            file.write(data)
            os.fchown(file.fileno(), *owner)
            os.fchmod(file.fileno(), mode)
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, path)
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            os.unlink(temporary)
        raise
    sync(path.parent)


def link(target, path):
    temporary = path.with_name(f".{path.name}.new")
    with contextlib.suppress(FileNotFoundError):
        temporary.unlink()
    temporary.symlink_to(target)
    os.replace(temporary, path)
    sync(path.parent)


def owner(path):
    found = os.stat(path)
    return found.st_uid, found.st_gid


def read(path):
    return path.read_text(encoding="utf-8", errors="surrogateescape")


def encoded(text):
    return text.encode("utf-8", errors="surrogateescape")


def lines_of(text):
    """The lines systemd reads. `str.splitlines` also splits at characters a value may hold."""
    return text.removesuffix("\n").split("\n")


def assignments(text):
    """The variables a systemd EnvironmentFile sets; the last assignment wins."""
    values = {}
    for line in lines_of(text):
        if found := ASSIGNMENT.fullmatch(line):
            value = found[2].strip()
            if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"":
                value = value[1:-1]
            values[found[1]] = value
    return values


class Host:
    def __init__(self, root, prefix, health_timeout=30):
        self.root = Path(root)
        self.prefix = prefix
        self.health_timeout = health_timeout
        self.gateway_unit, self.hub_unit = f"{prefix}-gateway.service", f"{prefix}-hub.service"
        self.gateway_opt, self.hub_opt = f"/opt/{prefix}-gateway", f"/opt/{prefix}-hub"
        self.gateway_db_name, self.hub_db_name = (f"/var/lib/{prefix}/{name}.db" for name in ("gateway", "hub"))
        self.gateway_env_name, self.hub_env_name = (f"/etc/{prefix}/{name}.env" for name in ("gateway", "hub"))
        self.gateway_db, self.hub_db = self.at(self.gateway_db_name), self.at(self.hub_db_name)
        self.gateway_env, self.hub_env = self.at(self.gateway_env_name), self.at(self.hub_env_name)
        self.warnings = []

    def at(self, path):
        """The file for an absolute `path` of the host. Its contents always name the path itself."""
        return self.root / path.lstrip("/")

    def unit_file(self, unit):
        return self.at(f"{UNITS}/{unit}")

    def systemctl(self, *args, check=True):
        done = subprocess.run(["systemctl", "--no-ask-password", *args], stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=120)
        ensure(not check or done.returncode == 0,
               f"systemctl {' '.join(args)} failed: {done.stderr.strip()[-300:]}")
        return done

    def is_active(self, unit):
        # `activating` counts: such a unit can still open the database.
        state = self.systemctl("show", "--property=ActiveState", "--value", unit, check=False).stdout.strip()
        return state not in ("", "inactive", "failed")

    def is_enabled(self, unit):
        return self.systemctl("is-enabled", "--quiet", unit, check=False).returncode == 0

    def stop(self, unit):
        self.systemctl("stop", unit)
        ensure(not self.is_active(unit), f"{unit} is still running after a stop")

    # ------------------------------------------------------------ reading the host

    def moved(self):
        """Whether the database already has its new name. Refuses every state that could start a blank or a wrong Hub."""
        old, new = os.path.lexists(self.gateway_db), os.path.lexists(self.hub_db)
        linked = self.gateway_db.is_symlink() and os.readlink(self.gateway_db) in ("hub.db", self.hub_db_name)
        ensure(old or new, f"no Hub database: neither {self.gateway_db_name} nor {self.hub_db_name} exists")
        if new:
            ensure(self.hub_db.is_file() and not self.hub_db.is_symlink(), f"{self.hub_db_name} is not a regular file")
            ensure(not old or linked,
                   f"{self.gateway_db_name} and {self.hub_db_name} compete as the Hub's database. Keep the one that "
                   "holds the Hub's data and move the other away")
            return True
        ensure(self.gateway_db.is_file() and not self.gateway_db.is_symlink(),
               f"{self.gateway_db_name} is not a regular file")
        for suffix in ("-wal", "-shm", "-journal"):
            ensure(not os.path.lexists(f"{self.hub_db}{suffix}"),
                   f"{self.hub_db_name}{suffix} exists without its database; move it away")
        return False

    def environment(self, path):
        ensure(path.is_file(), f"no Hub environment at /{path.relative_to(self.root)}")
        values = assignments(read(path))
        named = values.get("ORBIT_NAME_PREFIX", DEFAULT_PREFIX)
        ensure(named == self.prefix,
               f"/{path.relative_to(self.root)} sets the name prefix {named!r}, not {self.prefix!r}: "
               "run this with the Hub's own ORBIT_NAME_PREFIX")
        return values

    def release(self, opt, binary):
        """The release `current` selects: its ID and manifest, with the binary checked against it."""
        folder = self.at(opt)
        try:
            release = os.readlink(folder / "current")
        except OSError:
            return None
        ensure(re.fullmatch(r"[0-9a-f]{12}", release), f"{opt}/current does not name a release")
        if not (folder / release).is_dir():
            return None
        return release, self.manifest(opt, release, binary)

    def manifest(self, opt, release, binary):
        folder = self.at(opt) / release
        try:
            manifest = json.loads((folder / "release.json").read_text())
            commit, digest = manifest["commit"], manifest["sha256"]
        except (OSError, ValueError, KeyError, TypeError):
            raise Refused(f"{opt}/{release} has no valid release.json") from None
        ensure(re.fullmatch(r"[0-9a-f]{40}", str(commit)) and commit.startswith(release),
               f"{opt}/{release}/release.json names another commit")
        file = folder / "bin" / binary
        ensure(file.is_file() and sha256(file) == digest,
               f"{opt}/{release}/bin/{binary} does not match its release.json")
        return manifest

    def key_dir(self, env):
        return self.at(env.get("ORBIT_SSH_KEY_DIR", f"/etc/{self.prefix}/ssh"))

    def check_keys(self, env):
        folder = self.key_dir(env)
        ensure((folder / "gateway").is_file() or (folder / "hub").is_file(), "the Hub has no SSH key to keep")
        for suffix in ("", ".pub"):
            old, new = folder / f"gateway{suffix}", folder / f"hub{suffix}"
            ensure(not (old.is_file() and new.is_file()) or old.read_bytes() == new.read_bytes(),
                   f"ssh/gateway{suffix} and ssh/hub{suffix} hold different SSH keys; keep the one the nodes trust")

    def check_no_release(self, database):
        """A release in progress owns the unit, the links and the database."""
        helpers = self.systemctl("list-units", "--plain", "--no-legend",
                                 "--state=active,activating,reloading,deactivating",
                                 f"{self.prefix}-gateway-release-*", f"{self.prefix}-hub-release-*").stdout.split()
        ensure(not helpers, f"a Hub release is being switched ({helpers[0] if helpers else ''}); wait for it to settle")
        with contextlib.closing(connect(database, "ro")) as db:
            # A release from before the records took the Hub's name still serves some hosts.
            tables = [name for name, in db.execute(
                "SELECT name FROM sqlite_schema WHERE type = 'table' AND name IN ('hub_releases', 'gateway_releases')")]
            ensure(tables, f"{database.name} is not a Hub database: it has no release records")
            active = any(db.execute(f"SELECT 1 FROM {table} WHERE outcome IN ('queued', 'running')").fetchone()
                         for table in tables)
        ensure(not active, "a Hub release is queued or running; wait for it to settle")

    # ------------------------------------------------------------ the new files

    def hub_environment(self):
        """gateway.env with the new database and setting names. Every other line, secrets included, stays byte for byte."""
        text = read(self.gateway_env)
        values = assignments(text)
        ensure(values.get("ORBIT_DB") == self.gateway_db_name,
               f"{self.gateway_env_name} does not set ORBIT_DB={self.gateway_db_name}")
        renamed = {f"ORBIT_GATEWAY_{name}": f"ORBIT_HUB_{name}" for name in SETTINGS}
        lines = []
        for line in lines_of(text):
            found = ASSIGNMENT.fullmatch(line)
            name = found[1] if found else None
            if name == "ORBIT_DB":
                line = f"ORBIT_DB={self.hub_db_name}"
            elif name in renamed:
                if renamed[name] in values:
                    continue  # The Hub already reads its newer name first.
                line = f"{renamed[name]}={found[2]}"
            lines.append(line)
        return "\n".join(lines) + "\n"

    def hub_units(self):
        """The installed unit and its drop-ins under the new names: {file name in the units folder: text}."""
        main = self.unit_file(self.gateway_unit)
        ensure(main.is_file(), f"{UNITS}/{self.gateway_unit} is not installed")
        files = {self.hub_unit: self.translated(read(main), main=True)}
        dropins = self.unit_file(f"{self.gateway_unit}.d")
        for path in sorted(dropins.glob("*.conf")) if dropins.is_dir() else ():
            if path.name != ROLLBACK_DROPIN:
                files[f"{self.hub_unit}.d/{path.name}"] = self.translated(read(path))
        starts, environments = [], []
        for text in files.values():
            for key, values in (("ExecStart", starts), ("EnvironmentFile", environments)):
                for value in re.findall(rf"^[ \t]*{key}[ \t]*=[ \t]*(.*?)[ \t]*$", text, re.MULTILINE):
                    if value:
                        values.append(value.lstrip("@-:+!"))
                    else:
                        values.clear()
        binary = f"{self.hub_opt}/current/bin/orbit-hub"
        ensure(len(starts) == 1 and starts[0].split()[0] == binary,
               f"{self.gateway_unit} does not run {self.gateway_opt}/current/bin/orbit-gateway")
        ensure(self.hub_env_name in environments, f"{self.gateway_unit} does not read {self.gateway_env_name}")
        ensure(not any("ORBIT_DB=" in text for text in files.values()),
               f"{self.gateway_unit} sets ORBIT_DB itself; set it only in {self.gateway_env_name}")
        return files

    def translated(self, text, main=False):
        end = r"(?=[/\s\"';]|$)"
        lines = []
        for line in lines_of(text):
            key = line.split("=", 1)[0].strip()
            if key == "ReadWritePaths":
                # The Hub settles the journal of a release that the other layout launched.
                line = re.sub(rf"(-?){re.escape(self.gateway_opt)}{end}(\S*)", rf"\g<0> \g<1>{self.hub_opt}\2", line)
            elif key == "Description" and main:
                line = "Description=Orbit Hub"
            else:
                line = re.sub(re.escape(self.gateway_opt) + end, self.hub_opt, line)
                line = re.sub(rf"/bin/orbit-gateway{end}", "/bin/orbit-hub", line)
                line = re.sub(re.escape(self.gateway_env_name) + end, self.hub_env_name, line)
            lines.append(line)
            if main and line.strip() == "[Unit]":
                lines.append(f"Conflicts={self.gateway_unit}")
        ensure(not main or f"Conflicts={self.gateway_unit}" in lines, f"{self.gateway_unit} has no [Unit] section")
        return "\n".join(lines) + "\n"

    # ------------------------------------------------------------ the move

    def inspect(self):
        """Everything that can refuse the move, before anything changes."""
        moved = self.moved()
        env = self.environment(self.hub_env if moved and self.hub_env.is_file() else self.gateway_env)
        self.check_keys(env)
        self.check_no_release(self.hub_db if moved else self.gateway_db)
        if moved:
            hub = self.release(self.hub_opt, "orbit-hub")
            ensure(hub, f"{self.hub_opt}/current selects no release")
            # A rollback makes the old unit start at boot again. A cut-off move leaves both at the same release.
            rolled_back = self.is_active(self.gateway_unit) or (
                self.is_enabled(self.gateway_unit)
                and self.release(self.gateway_opt, "orbit-gateway") not in (None, hub))
            ensure(not rolled_back,
                   f"{self.gateway_unit} serves the migrated database after a rollback. Deploy a release from "
                   f"{self.hub_opt} to move forward again")
        else:
            selected = self.release(self.gateway_opt, "orbit-gateway")
            ensure(selected, f"{self.gateway_opt}/current selects no release")
            release, manifest = selected
            version = subprocess.run([self.at(self.gateway_opt) / release / "bin/orbit-gateway", "--version"],
                                     env={"PATH": os.defpath}, stdin=subprocess.DEVNULL, capture_output=True,
                                     text=True, timeout=30).stdout.strip()
            ensure(version == f"orbit-hub {manifest['commit']}",
                   f"the serving release {release} names itself {version[:80]!r}, not orbit-hub: deploy a release "
                   "that is built as orbit-hub first")
            ensure(not self.is_active(self.hub_unit), f"{self.hub_unit} already runs on {self.gateway_db_name}")
            hub = self.at(self.hub_opt)
            ensure(not os.path.lexists(hub / "current") or os.readlink(hub / "current") == release,
                   f"{self.hub_opt}/current already selects another release")
            ensure(not (hub / release).exists() or self.manifest(self.hub_opt, release, "orbit-hub") == manifest,
                   f"{self.hub_opt}/{release} already holds another artifact")
            self.hub_environment()
            size = self.gateway_db.stat().st_size
            wal = Path(f"{self.gateway_db}-wal")
            size += wal.stat().st_size if wal.is_file() else 0
            ensure(shutil.disk_usage(self.gateway_db.parent).free > size + (64 << 20),
                   f"/var/lib/{self.prefix} has no room for a copy of the database")
        if not moved or not self.unit_file(self.hub_unit).is_file():
            self.hub_units()
        # Conflicts= means that starting the old unit stops the new one, so nothing else may pull it in.
        pulls = re.compile(rf"^(?:Requires|Wants|BindsTo|Upholds)=.*\b{re.escape(self.gateway_unit)}", re.MULTILINE)
        own = (self.gateway_unit, self.hub_unit)
        for path in sorted(self.at(UNITS).rglob("*")):
            relative = path.relative_to(self.at(UNITS))
            if path.is_file() and not path.is_symlink() and not relative.parts[0].startswith(own) and pulls.search(read(path)):
                self.warnings.append(f"{UNITS}/{relative} starts {self.gateway_unit}: point it at {self.hub_unit}")
        return moved

    def install_files(self, regenerate):
        """Write the environment, keys, units and release. A migrated host only gets what it lacks."""
        if regenerate or not self.hub_env.is_file():
            found = self.gateway_env.stat()
            write(self.hub_env, encoded(self.hub_environment()), stat.S_IMODE(found.st_mode) & 0o640,
                  owner(self.gateway_env))
        folder = self.key_dir(assignments(read(self.hub_env)))
        for suffix in ("", ".pub"):
            old, new = folder / f"gateway{suffix}", folder / f"hub{suffix}"
            if old.is_file() and not new.is_file():
                write(new, old.read_bytes(), 0o600, owner(old))
        if regenerate or not self.unit_file(self.hub_unit).is_file():
            self.at(f"{UNITS}/{self.hub_unit}.d").mkdir(exist_ok=True)
            for name, text in self.hub_units().items():
                write(self.at(f"{UNITS}/{name}"), encoded(text), 0o644, owner(self.unit_file(self.gateway_unit)))
        if regenerate:
            self.install_release()
        self.systemctl("daemon-reload")

    def install_release(self):
        """The serving release as `<prefix>-hub` installs it: the same commit and bytes under the new binary name."""
        release, manifest = self.release(self.gateway_opt, "orbit-gateway")
        source, target = self.at(self.gateway_opt), self.at(self.hub_opt)
        if not target.is_dir():
            target.mkdir(mode=stat.S_IMODE(source.stat().st_mode))
            os.chown(target, *owner(source))
        if not (target / release).is_dir():
            stage = Path(tempfile.mkdtemp(dir=target))
            try:
                (stage / "bin").mkdir(mode=0o755)
                shutil.copyfile(source / release / "bin/orbit-gateway", stage / "bin/orbit-hub")
                ensure(sha256(stage / "bin/orbit-hub") == manifest["sha256"], "the copied binary does not verify")
                (stage / "bin/orbit-hub").chmod(0o755)
                write(stage / "release.json", (source / release / "release.json").read_bytes(), 0o600, owner(source))
                stage.chmod(stat.S_IMODE((source / release).stat().st_mode))
                for path in (stage, stage / "bin", stage / "bin/orbit-hub"):
                    os.chown(path, *owner(source))
                with open(stage / "bin/orbit-hub", "rb") as file:
                    os.fsync(file.fileno())
                sync(stage / "bin")
                os.rename(stage, target / release)
            finally:
                shutil.rmtree(stage, ignore_errors=True)
        link(release, target / "current")

    def move_database(self):
        """With the Hub stopped: fold the write-ahead log in, keep a copy, and give the one file its new name."""
        checkpoint(self.gateway_db)
        keep = self.gateway_db.with_name("pre-hub-migration")
        keep.mkdir(mode=0o700, exist_ok=True)
        os.chown(keep, *owner(self.gateway_db))
        staged = keep / ".gateway.db"
        with open(self.gateway_db, "rb") as source, open(
                os.open(staged, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "wb") as copy:
            shutil.copyfileobj(source, copy, 1 << 20)
            os.fchown(copy.fileno(), *owner(self.gateway_db))
            copy.flush()
            os.fsync(copy.fileno())
        os.replace(staged, keep / "gateway.db")
        sync(keep)
        ensure(not os.path.lexists(self.hub_db), f"{self.hub_db_name} appeared during the move")
        os.rename(self.gateway_db, self.hub_db)
        sync(self.hub_db.parent)

    def start(self):
        # Never leave the host without a unit to start at boot. Conflicts= keeps the two from running together.
        self.systemctl("enable", self.hub_unit)
        if self.is_enabled(self.gateway_unit):
            self.systemctl("disable", self.gateway_unit)
        self.systemctl("reset-failed", self.hub_unit, check=False)
        self.systemctl("start", self.hub_unit)
        release, manifest = self.release(self.hub_opt, "orbit-hub")
        ensure(self.healthy(manifest["commit"]), f"{self.hub_unit} did not serve /health at release {release} within "
                                                 f"{self.health_timeout} s; see journalctl -u {self.hub_unit}")

    def healthy(self, commit):
        """The same process answers /health with `commit` throughout the window."""
        host, _, port = assignments(read(self.hub_env)).get("ORBIT_LISTEN", "127.0.0.1:8080").rpartition(":")
        url = f"http://{ {'0.0.0.0': '127.0.0.1', '[::]': '[::1]'}.get(host, host) }:{port}/health"
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        deadline, since, serving = time.monotonic() + self.health_timeout, None, None
        while time.monotonic() < deadline:
            pid = self.systemctl("show", "--property=MainPID", "--value", self.hub_unit, check=False).stdout.strip()
            try:
                with opener.open(url, timeout=2) as response:
                    body = json.loads(response.read(64 * 1024))
                ok = pid not in ("", "0") and body.get("status") == "ok" and body.get("version") == commit
            except (OSError, ValueError, AttributeError):
                ok = False
            if not ok:
                since = None
            elif since is None or pid != serving:
                since, serving = time.monotonic(), pid
            elif time.monotonic() - since >= min(HEALTH_WINDOW, self.health_timeout / 10):
                return True
            time.sleep(min(0.5, self.health_timeout / 50))
        return False

    def retire_copies(self):
        """The serving release must have one layout: the Hub refuses to deploy or roll back to a commit in both."""
        retired = self.at(self.gateway_opt) / ".retired"
        shutil.rmtree(retired, ignore_errors=True)
        for folder in sorted(self.at(self.hub_opt).iterdir()):
            old = self.at(self.gateway_opt) / folder.name
            if not re.fullmatch(r"[0-9a-f]{12}", folder.name) or not (old / "release.json").is_file():
                continue
            manifest = self.manifest(self.hub_opt, folder.name, "orbit-hub")
            ensure(json.loads((old / "release.json").read_text()) == manifest,
                   f"{self.gateway_opt}/{folder.name} and {self.hub_opt}/{folder.name} hold different artifacts")
            if (old / "backups").is_dir():
                kept = folder / "backups"
                if not kept.is_dir():
                    kept.mkdir(mode=stat.S_IMODE((old / "backups").stat().st_mode))
                    os.chown(kept, *owner(old / "backups"))
                for backup in sorted((old / "backups").iterdir()):
                    ensure(not os.path.lexists(kept / backup.name), f"{kept}/{backup.name} already exists")
                    shutil.move(backup, kept / backup.name)
                sync(kept)
            shutil.rmtree(self.at(self.gateway_opt) / "artifacts" / manifest["commit"], ignore_errors=True)
            # A release that is only half removed would still count as retained.
            os.rename(old, retired)
            shutil.rmtree(retired)
        if self.unit_file(self.gateway_unit).is_file():
            path = self.unit_file(f"{self.gateway_unit}.d") / ROLLBACK_DROPIN
            path.parent.mkdir(exist_ok=True)
            text = f"[Unit]\nConflicts={self.hub_unit}\n\n[Service]\nReadWritePaths=-{self.hub_opt}\n"
            if not path.is_file() or read(path) != text:
                write(path, encoded(text), 0o644, owner(self.unit_file(self.gateway_unit)))
                self.systemctl("daemon-reload")

    def can_put_back(self):
        """Only until `retire_copies`: both layouts still select the same release."""
        try:
            old = self.release(self.gateway_opt, "orbit-gateway")
            new = self.release(self.hub_opt, "orbit-hub")
        except (Refused, OSError):
            return False
        return old is not None and (new is None or old == new)

    def put_back(self, enabled):
        """Undo the move: the old unit gets the one database back under its old name and serves again."""
        if self.unit_file(self.hub_unit).is_file():
            self.stop(self.hub_unit)
            self.systemctl("disable", self.hub_unit, check=False)
        if self.hub_db.is_file():
            checkpoint(self.hub_db)
            if self.gateway_db.is_symlink():
                self.gateway_db.unlink()
            ensure(not os.path.lexists(self.gateway_db), f"{self.gateway_db_name} appeared during the move")
            os.rename(self.hub_db, self.gateway_db)
            sync(self.gateway_db.parent)
        keys = self.key_dir(assignments(read(self.gateway_env)))
        for path in (self.hub_env, self.unit_file(self.hub_unit), self.at(self.hub_opt) / "current",
                     *(keys / f"hub{suffix}" for suffix in ("", ".pub") if (keys / f"gateway{suffix}").is_file())):
            path.unlink(missing_ok=True)
        shutil.rmtree(self.unit_file(f"{self.hub_unit}.d"), ignore_errors=True)
        release, _ = self.release(self.gateway_opt, "orbit-gateway")
        shutil.rmtree(self.at(self.hub_opt) / release, ignore_errors=True)
        self.systemctl("daemon-reload")
        if enabled:
            self.systemctl("enable", self.gateway_unit)
        self.systemctl("start", self.gateway_unit)

    def migrate(self):
        moved = self.inspect()
        enabled = self.is_enabled(self.gateway_unit) or self.is_enabled(self.hub_unit)
        try:
            if not moved:
                say(f"stopping {self.gateway_unit}")
                self.stop(self.gateway_unit)
                self.check_no_release(self.gateway_db)
            self.install_files(regenerate=not moved)
            if not moved:
                self.move_database()
            if not self.gateway_db.is_symlink():
                # The old unit's environment still names gateway.db, so a rollback opens the same database.
                link("hub.db", self.gateway_db)
            say(f"starting {self.hub_unit}")
            self.start()
        except BaseException as error:
            for number in (signal.SIGINT, signal.SIGTERM):
                signal.signal(number, signal.SIG_IGN)
            reason = str(error) or type(error).__name__
            if not self.can_put_back():
                raise Refused(f"{reason}. {self.gateway_unit} has no release to go back to") from error
            say(f"the move failed; putting {self.gateway_unit} back")
            try:
                self.put_back(enabled)
            except Exception as failure:
                raise Refused(f"{reason}. {self.gateway_unit} could not be put back either: {failure}. Fix that and "
                              "run this again; it never starts a Hub on a blank database") from error
            raise Refused(f"{reason}. {self.gateway_unit} serves again") from error
        self.retire_copies()
        return moved


def connect(path, mode):
    return sqlite3.connect(f"file:{quote(str(path))}?mode={mode}", uri=True, timeout=5)


def checkpoint(path):
    """Switch the stopped Hub's database from WAL to DELETE, which folds the log in and fails while another process
    holds the file. The one file is then the whole database."""
    try:
        with contextlib.closing(connect(path, "rw")) as db:
            mode = db.execute("PRAGMA journal_mode = DELETE").fetchone()[0]
            ensure(mode == "delete", f"{path.name} stayed in {mode} mode")
            result = db.execute("PRAGMA quick_check").fetchone()[0]
            ensure(result == "ok", f"{path.name} fails its integrity check")
    except sqlite3.Error as error:
        raise Refused(f"could not checkpoint {path.name}: {error}") from error
    for suffix in ("-wal", "-shm", "-journal"):
        ensure(not os.path.lexists(f"{path}{suffix}"), f"{path.name}{suffix} is still there after the checkpoint")


def interrupted(number, _frame):
    raise Refused(f"interrupted by {signal.Signals(number).name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="only check that the host can move; change nothing")
    parser.add_argument("--root", default="/", help="the host's file system root, for a test fixture")
    parser.add_argument("--health-timeout", type=float, default=30, metavar="SECONDS",
                        help="how long the new unit may take to serve (default: 30)")
    args = parser.parse_args()
    prefix = os.environ.get("ORBIT_NAME_PREFIX", DEFAULT_PREFIX)
    host = Host(args.root, prefix, args.health_timeout)
    try:
        ensure(PREFIX.fullmatch(prefix), "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, "
                                         "starting with a letter")
        ensure(args.root != "/" or os.geteuid() == 0, "run this as root")
        folder = host.at("/run/lock")
        folder.mkdir(parents=True, exist_ok=True)
        with open(folder / f"{prefix}-hub-migration.lock", "w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise Refused("another migration is running") from None
            if args.check:
                moved = host.inspect()
                say(f"{prefix}: " + ("already moved to its hub names" if moved else "can move to its hub names"))
            else:
                signal.signal(signal.SIGHUP, signal.SIG_IGN)
                for number in (signal.SIGINT, signal.SIGTERM):
                    signal.signal(number, interrupted)
                moved = host.migrate()
                say(f"{host.hub_unit} serves {host.hub_db_name}" + (" (already moved)" if moved else ""))
        for warning in host.warnings:
            say(f"warning: {warning}")
    except (Refused, OSError, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"migrate-hub-host: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
