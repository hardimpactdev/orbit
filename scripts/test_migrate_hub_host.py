"""Runs migrate-hub-host.py against a temporary root with a stub systemctl and a real /health server."""

import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest

SCRIPT = Path(__file__).with_name("migrate-hub-host.py")
COMMIT, PREVIOUS = "a" * 40, "b" * 40
RELEASE, RETAINED = COMMIT[:12], PREVIOUS[:12]
SECRETS = "APP_KEY=base64:c3ludGhldGljLWFwcC1rZXk=\nORBIT_NATS_SEED='base64:synthetic seed \u2028 = #1'\n"

# Keeps each unit's state in files. A started unit opens the database its environment names, as the Hub does, and
# creates a blank one when there is none.
SYSTEMCTL = r'''#!/usr/bin/env python3
import os, re, sqlite3, sys
from pathlib import Path
state, root = Path(os.environ["STUB_STATE"]), Path(os.environ["STUB_ROOT"])
args = [a for a in sys.argv[1:] if a != "--no-ask-password"]
with open(state / "log", "a") as log:
    log.write(" ".join(args) + "\n")
command, unit = args[0], args[-1]
active, enabled = state / f"active-{unit}", state / f"enabled-{unit}"
if (state / f"fail-{command}-{unit}").exists():
    sys.exit(f"{command} {unit} was refused")
if command == "show":
    if "--property=MainPID" in args:
        print(4242 if active.exists() else 0)
    else:
        print("active" if active.exists() else "inactive")
elif command == "is-enabled":
    sys.exit(not enabled.exists())
elif command == "enable":
    enabled.touch()
elif command == "disable":
    enabled.unlink(missing_ok=True)
elif command == "stop":
    active.unlink(missing_ok=True)
elif command == "start":
    text = (root / "etc/systemd/system" / unit).read_text()
    env = (root / re.search(r"^EnvironmentFile=/(.*)$", text, re.M)[1]).read_text()
    binary = root / re.search(r"^ExecStart=/(\S+)$", text, re.M)[1]
    if not binary.is_file():
        sys.exit(f"{unit}: no {binary}")
    database = root / re.findall(r"^ORBIT_DB=/(.*)$", env, re.M)[-1]
    with open(state / "opened", "a") as opened:
        opened.write(f"{unit} {database.resolve().name} {database.is_file()}\n")
    db = sqlite3.connect(database)
    db.execute("PRAGMA journal_mode = WAL")
    db.close()
    active.touch()
elif command == "list-units" and (state / "helper").exists():
    print((state / "helper").read_text())
'''


class Fixture(unittest.TestCase):
    prefix = "orbit"

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name)
        self.root, self.state = self.tmp / "root", self.tmp / "state"
        self.state.mkdir()
        (self.tmp / "bin").mkdir()
        self.script(self.tmp / "bin/systemctl", SYSTEMCTL)
        self.commit = COMMIT  # What the Hub's /health reports; None while it is broken.
        self.gateway_unit, self.hub_unit = f"{self.prefix}-gateway.service", f"{self.prefix}-hub.service"
        self.serve()
        self.install()

    def script(self, path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(0o755)

    def serve(self):
        test = self

        class Health(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                up = test.active(test.hub_unit) and test.commit
                self.send_response(200 if up else 503)
                self.end_headers()
                self.wfile.write(json.dumps({"status": "ok", "version": test.commit}).encode())

            def log_message(self, *_):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Health)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.port = server.server_port

    def at(self, path):
        return self.root / path.lstrip("/").replace("PREFIX", self.prefix)

    def install(self):
        """A live Hub host from before the move, with committed writes that are only in the WAL."""
        for folder in ("/etc/PREFIX/ssh", "/var/lib/PREFIX", "/etc/systemd/system", "/opt/PREFIX-gateway/artifacts"):
            self.at(folder).mkdir(parents=True)
        self.add_release(COMMIT, f'#!/bin/sh\necho "orbit-hub {COMMIT}"\n')
        self.add_release(PREVIOUS, f'#!/bin/sh\necho "orbit-gateway {PREVIOUS}"\n')
        self.at("/opt/PREFIX-gateway/current").symlink_to(RELEASE)
        self.at(f"/opt/PREFIX-gateway/artifacts/{COMMIT}").mkdir()
        # The snapshot from before this release: a rollback with its database restores exactly this path.
        snapshot = self.at(f"/opt/PREFIX-gateway/{RETAINED}/backups/op-1")
        snapshot.mkdir(parents=True)
        (snapshot / "gateway.db").write_text("historical backup")
        own = self.at(f"/opt/PREFIX-gateway/{RELEASE}/backups/op-0")
        own.mkdir(parents=True)
        (own / "gateway.db").write_text("older backup")
        self.keys = {"gateway": b"synthetic private key\n\x00\xff", "gateway.pub": b"ssh-ed25519 synthetic hub\n"}
        for name, data in self.keys.items():
            self.at(f"/etc/PREFIX/ssh/{name}").write_bytes(data)
        self.at("/etc/PREFIX/ssh/gateway").chmod(0o600)
        self.env = (f"# The Hub\n{SECRETS}ORBIT_DB=/var/lib/{self.prefix}/gateway.db\n"
                    f"ORBIT_LISTEN=0.0.0.0:{self.port}\nORBIT_GATEWAY_RELEASE_KEEP=4\nORBIT_GATEWAY_HOSTS=old.example.com\n"
                    "ORBIT_HUB_HOSTS=hub.example.com\nORBIT_GATEWAY_URL=http://10.0.0.1:8080\n"
                    + ("" if self.prefix == "orbit" else f"ORBIT_NAME_PREFIX={self.prefix}\n"))
        self.at("/etc/PREFIX/gateway.env").write_text(self.env, encoding="utf-8")
        self.at("/etc/PREFIX/gateway.env").chmod(0o600)
        self.at(f"/etc/systemd/system/{self.gateway_unit}").write_text(
            f"[Unit]\nDescription=Orbit Gateway\nAfter=network-online.target orbit-nats.service\n\n"
            f"[Service]\nUser=orbit-gateway\nEnvironmentFile=/etc/{self.prefix}/gateway.env\n"
            f"ExecStart=/opt/{self.prefix}-gateway/current/bin/orbit-gateway\nProtectSystem=strict\n"
            f"ReadWritePaths=/var/lib/{self.prefix} /opt/{self.prefix}-gateway\n\n[Install]\nWantedBy=multi-user.target\n")
        dropin = self.at(f"/etc/systemd/system/{self.gateway_unit}.d/proxy.conf")
        dropin.parent.mkdir()
        dropin.write_text("[Service]\nEnvironment=HTTPS_PROXY=http://10.0.0.1:3128\n")
        for state in ("active", "enabled"):
            (self.state / f"{state}-{self.gateway_unit}").touch()
        database = self.at("/var/lib/PREFIX/gateway.db")
        with contextlib.closing(sqlite3.connect(database)) as db:
            db.execute("PRAGMA journal_mode = WAL")
            db.execute("CREATE TABLE hub_releases (id INTEGER PRIMARY KEY, outcome TEXT NOT NULL)")
            db.execute("CREATE TABLE sample (n INTEGER)")
            db.execute("INSERT INTO sample VALUES (1)")
            db.commit()
        # A Hub that was killed: its last commit is in the WAL and nowhere else.
        subprocess.run([sys.executable, "-c",
                        "import os, sqlite3, sys\ndb = sqlite3.connect(sys.argv[1])\n"
                        "db.execute('INSERT INTO sample VALUES (42)'); db.commit(); os._exit(0)", database], check=True)
        self.assertGreater(Path(f"{database}-wal").stat().st_size, 0)

    def add_release(self, commit, binary):
        folder = self.at(f"/opt/PREFIX-gateway/{commit[:12]}")
        self.script(folder / "bin/orbit-gateway", binary)
        digest = hashlib.sha256(binary.encode()).hexdigest()
        (folder / "release.json").write_text(json.dumps({"commit": commit, "sha256": digest}))

    def command(self, *args, timeout="10"):
        return [sys.executable, SCRIPT, "--root", str(self.root), "--health-timeout", timeout, *args]

    def environ(self, prefix=None):
        env = {"PATH": f"{self.tmp / 'bin'}:{os.environ['PATH']}", "STUB_STATE": str(self.state),
               "STUB_ROOT": str(self.root)}
        prefix = prefix or self.prefix
        return env if prefix == "orbit" else env | {"ORBIT_NAME_PREFIX": prefix}

    def run_script(self, *args, prefix=None, timeout="10"):
        done = subprocess.run(self.command(*args, timeout=timeout), env=self.environ(prefix), capture_output=True, text=True, timeout=60)
        for secret in ("c3ludGhldGljLWFwcC1rZXk", "synthetic seed", "synthetic private key"):
            self.assertNotIn(secret, done.stdout + done.stderr)
        return done

    def migrate(self):
        done = self.run_script()
        self.assertEqual(done.returncode, 0, done.stderr)
        return done

    def refuse(self, message, *args, prefix=None):
        """A refusal before the Hub stops changes nothing at all."""
        before = self.snapshot()
        done = self.run_script(*args, prefix=prefix)
        self.assertEqual(done.returncode, 1, done.stdout)
        self.assertRegex(done.stderr, message)
        self.assertEqual(self.snapshot(), before)
        self.assertNotRegex(self.log(), r"(?m)^(stop|start|enable|disable|daemon-reload)")

    def snapshot(self):
        files = {}
        for path in sorted(self.root.rglob("*")):
            name = str(path.relative_to(self.root))
            if path.is_symlink():
                files[name] = os.readlink(path)
            # A reader of a WAL database may leave its shared memory and an empty log.
            elif path.is_file() and not name.endswith(("-shm", ".lock")) and not (
                    name.endswith("-wal") and not path.stat().st_size):
                files[name] = (stat.S_IMODE(path.stat().st_mode), path.read_bytes())
        return files

    def log(self):
        log = self.state / "log"
        return log.read_text() if log.exists() else ""

    def active(self, unit):
        return (self.state / f"active-{unit}").exists()

    def enabled(self, unit):
        return (self.state / f"enabled-{unit}").exists()

    def rows(self, name):
        with contextlib.closing(sqlite3.connect(f"file:{self.at(f'/var/lib/PREFIX/{name}')}?mode=rw", uri=True)) as db:
            return [n for n, in db.execute("SELECT n FROM sample ORDER BY n")]

    def assert_put_back(self, before):
        """The old Hub serves the same data again, and nothing of the new names is left to confuse a later release."""
        self.assertEqual((self.active(self.gateway_unit), self.active(self.hub_unit)), (True, False))
        self.assertEqual((self.enabled(self.gateway_unit), self.enabled(self.hub_unit)), (True, False))
        self.assertEqual(self.rows("gateway.db"), [1, 42])

        def settled(files):
            return {name: value for name, value in files.items()
                    if "/gateway.db" not in name and "pre-hub-migration" not in name}
        self.assertEqual(settled(self.snapshot()), settled(before))
        self.assertFalse(self.at("/var/lib/PREFIX/gateway.db").is_symlink())
        self.assertFalse(os.path.lexists(self.at("/var/lib/PREFIX/hub.db")))


class MoveTests(Fixture):
    def test_moves_the_database_without_losing_a_wal_commit_and_starts_the_hub_on_it(self):
        self.migrate()
        database = self.at("/var/lib/PREFIX/hub.db")
        self.assertFalse(database.is_symlink())
        self.assertEqual(self.rows("hub.db"), [1, 42])
        # One database under two names: the old unit and its environment still open the live one.
        self.assertEqual(os.readlink(self.at("/var/lib/PREFIX/gateway.db")), "hub.db")
        self.assertEqual(self.rows("gateway.db"), [1, 42])
        copy = self.at("/var/lib/PREFIX/pre-hub-migration/gateway.db")
        self.assertEqual((stat.S_IMODE(copy.stat().st_mode), stat.S_IMODE(copy.parent.stat().st_mode)), (0o600, 0o700))
        with contextlib.closing(sqlite3.connect(copy)) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM sample").fetchone(), (2,))
        # The database existed when the Hub opened it, so no blank one was made.
        self.assertEqual((self.state / "opened").read_text(), f"{self.hub_unit} hub.db True\n")
        self.assertEqual((self.active(self.gateway_unit), self.active(self.hub_unit)), (False, True))
        self.assertEqual((self.enabled(self.gateway_unit), self.enabled(self.hub_unit)), (False, True))
        log = self.log()
        self.assertLess(log.index(f"stop {self.gateway_unit}"), log.index(f"start {self.hub_unit}"))

    def test_keeps_the_ssh_key_bytes_private_under_the_new_names(self):
        self.migrate()
        for name, data in self.keys.items():
            new = self.at(f"/etc/PREFIX/ssh/{name.replace('gateway', 'hub')}")
            self.assertEqual(new.read_bytes(), data)
            self.assertEqual(stat.S_IMODE(new.stat().st_mode), 0o600)
            self.assertEqual(self.at(f"/etc/PREFIX/ssh/{name}").read_bytes(), data)

    def test_writes_the_hub_environment_and_leaves_the_old_one(self):
        self.migrate()
        path = self.at("/etc/PREFIX/hub.env")
        expected = (self.env.replace("/gateway.db", "/hub.db")
                    .replace("ORBIT_GATEWAY_RELEASE_KEEP", "ORBIT_HUB_RELEASE_KEEP")
                    .replace("ORBIT_GATEWAY_HOSTS=old.example.com\n", ""))
        self.assertIn(SECRETS, expected)
        self.assertEqual(path.read_text(encoding="utf-8"), expected)
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        self.assertEqual(self.at("/etc/PREFIX/gateway.env").read_text(encoding="utf-8"), self.env)

    def test_installs_the_hub_unit_from_the_installed_one(self):
        self.migrate()
        units = self.at("/etc/systemd/system")
        self.assertEqual((units / self.hub_unit).read_text(),
                         f"[Unit]\nConflicts={self.gateway_unit}\nDescription=Orbit Hub\n"
                         "After=network-online.target orbit-nats.service\n\n"
                         f"[Service]\nUser=orbit-gateway\nEnvironmentFile=/etc/{self.prefix}/hub.env\n"
                         f"ExecStart=/opt/{self.prefix}-hub/current/bin/orbit-hub\nProtectSystem=strict\n"
                         f"ReadWritePaths=/var/lib/{self.prefix} /opt/{self.prefix}-gateway /opt/{self.prefix}-hub\n\n"
                         "[Install]\nWantedBy=multi-user.target\n")
        self.assertEqual((units / f"{self.hub_unit}.d/proxy.conf").read_text(),
                         (units / f"{self.gateway_unit}.d/proxy.conf").read_text())

    def test_the_serving_release_moves_and_the_retained_one_stays_for_a_rollback(self):
        self.migrate()
        hub, gateway = self.at("/opt/PREFIX-hub"), self.at("/opt/PREFIX-gateway")
        self.assertEqual(os.readlink(hub / "current"), RELEASE)
        manifest = json.loads((hub / RELEASE / "release.json").read_text())
        binary = (hub / RELEASE / "bin/orbit-hub").read_bytes()
        self.assertEqual(manifest, {"commit": COMMIT, "sha256": hashlib.sha256(binary).hexdigest()})
        # The Hub refuses a commit that both layouts hold, staged or retained.
        self.assertFalse((gateway / RELEASE).exists())
        self.assertFalse((gateway / "artifacts" / COMMIT).exists())
        self.assertEqual((hub / RELEASE / "backups/op-0/gateway.db").read_text(), "older backup")
        # The rollback target, its snapshot and the unit that runs it.
        self.assertTrue((gateway / RETAINED / "bin/orbit-gateway").is_file())
        self.assertEqual((gateway / RETAINED / "backups/op-1/gateway.db").read_text(), "historical backup")
        dropin = self.at(f"/etc/systemd/system/{self.gateway_unit}.d/50-hub-migration.conf").read_text()
        self.assertEqual(dropin, f"[Unit]\nConflicts={self.hub_unit}\n\n[Service]\nReadWritePaths=-/opt/{self.prefix}-hub\n")

    def test_a_second_run_changes_nothing(self):
        self.migrate()
        # What an operator changed since stays.
        with self.at("/etc/PREFIX/hub.env").open("a") as env:
            env.write("ORBIT_HUB_LABEL=Fleet Hub\n")
        before = self.snapshot()
        self.assertIn("already moved", self.migrate().stdout)
        self.assertEqual(self.snapshot(), before)
        self.assertNotIn(f"stop {self.hub_unit}", self.log())
        self.assertEqual(self.run_script("--check").returncode, 0)

    def test_a_check_changes_nothing(self):
        before = self.snapshot()
        done = self.run_script("--check")
        self.assertEqual((done.returncode, done.stdout), (0, f"{self.prefix}: can move to its hub names\n"))
        self.assertEqual(self.snapshot(), before)
        self.assertNotRegex(self.log(), r"(?m)^(stop|start|enable|disable|daemon-reload)")

    def test_warns_about_a_unit_that_would_start_the_old_one(self):
        self.at("/etc/systemd/system/report.service").write_text(f"[Unit]\nRequires={self.gateway_unit}\n")
        self.assertIn(f"report.service starts {self.gateway_unit}: point it at {self.hub_unit}", self.migrate().stdout)

    def test_a_run_cut_off_after_the_rename_continues(self):
        self.migrate()
        # As a power loss leaves it: moved, not linked, neither unit started, both layouts holding the release.
        self.at("/var/lib/PREFIX/gateway.db").unlink()
        self.add_release(COMMIT, f'#!/bin/sh\necho "orbit-hub {COMMIT}"\n')
        self.at("/opt/PREFIX-gateway/.retired").mkdir()
        for state in ("active", "enabled"):
            (self.state / f"{state}-{self.hub_unit}").unlink()
        (self.state / f"enabled-{self.gateway_unit}").touch()
        self.migrate()
        self.assertEqual(self.rows("hub.db"), [1, 42])
        self.assertEqual(os.readlink(self.at("/var/lib/PREFIX/gateway.db")), "hub.db")
        self.assertEqual((self.active(self.hub_unit), self.enabled(self.gateway_unit)), (True, False))
        self.assertFalse(self.at(f"/opt/PREFIX-gateway/{RELEASE}").exists())
        self.assertFalse(self.at("/opt/PREFIX-gateway/.retired").exists())


class RefusalTests(Fixture):
    def test_refuses_competing_databases(self):
        self.at("/var/lib/PREFIX/hub.db").write_bytes(b"another Hub")
        self.refuse("gateway.db and .*hub.db compete as the Hub's database")

    def test_refuses_a_link_to_another_database_and_a_missing_one(self):
        database = self.at("/var/lib/PREFIX/gateway.db")
        database.rename(database.with_name("elsewhere.db"))
        self.refuse("no Hub database")
        database.symlink_to("elsewhere.db")
        self.refuse("not a regular file")
        database.with_name("hub.db").write_bytes(b"another Hub")
        self.refuse("compete")

    def test_refuses_another_hubs_prefix(self):
        self.refuse("no Hub database", prefix="orbit-other")
        self.refuse("ORBIT_NAME_PREFIX must be", prefix="Orbit/..")
        env = self.at("/etc/PREFIX/gateway.env")
        env.write_text(env.read_text(encoding="utf-8") + "ORBIT_NAME_PREFIX=orbit-other\n", encoding="utf-8")
        self.refuse("sets the name prefix 'orbit-other'")

    def test_refuses_a_different_hub_key(self):
        self.at("/etc/PREFIX/ssh/hub").write_bytes(b"another key")
        self.refuse("hold different SSH keys")

    def test_refuses_a_release_from_before_the_rename(self):
        self.add_release(COMMIT, f'#!/bin/sh\necho "orbit-gateway {COMMIT}"\n')
        self.refuse("not orbit-hub: deploy a release")

    def test_refuses_while_a_release_is_in_progress(self):
        helper = self.state / "helper"
        helper.write_text(f"{self.prefix}-gateway-release-1.service loaded active running")
        self.refuse("a Hub release is being switched")
        helper.unlink()
        with contextlib.closing(sqlite3.connect(self.at("/var/lib/PREFIX/gateway.db"))) as db:
            db.execute("INSERT INTO hub_releases (outcome) VALUES ('queued')")
            db.commit()
            self.refuse("queued or running")
            # The records as a release from before they took the Hub's name holds them.
            db.execute("ALTER TABLE hub_releases RENAME TO gateway_releases")
            db.commit()
            self.refuse("queued or running")

    def test_refuses_a_unit_that_does_not_run_the_managed_release(self):
        dropin = self.at(f"/etc/systemd/system/{self.gateway_unit}.d/99-dev.conf")
        dropin.write_text("[Service]\nExecStart=\nExecStart=/home/dev/orbit-gateway\n")
        self.refuse("does not run /opt/")
        dropin.write_text("[Service]\nEnvironment=ORBIT_DB=/srv/other.db\n")
        self.refuse("sets ORBIT_DB itself")

    def test_refuses_to_undo_a_rollback(self):
        self.migrate()
        (self.state / f"active-{self.hub_unit}").unlink()
        (self.state / f"active-{self.gateway_unit}").touch()
        (self.state / "log").unlink()
        self.refuse("after a rollback")
        # Also while the rolled-back Hub is down, such as during a reboot.
        (self.state / f"active-{self.gateway_unit}").unlink()
        (self.state / f"enabled-{self.hub_unit}").unlink()
        (self.state / f"enabled-{self.gateway_unit}").touch()
        current = self.at("/opt/PREFIX-gateway/current")
        current.unlink()
        current.symlink_to(RETAINED)
        self.refuse("after a rollback")


class PutBackTests(Fixture):
    """A move that fails after the Hub stopped."""

    def test_an_unhealthy_hub_puts_the_old_unit_back_and_a_later_run_moves_it(self):
        before = self.snapshot()
        self.commit = PREVIOUS
        done = self.run_script(timeout="1")
        self.assertEqual(done.returncode, 1)
        self.assertRegex(done.stderr, f"did not serve /health at release {RELEASE}.*{self.gateway_unit} serves again")
        self.assert_put_back(before)
        self.commit = COMMIT
        self.migrate()
        self.assertEqual(self.rows("hub.db"), [1, 42])

    def test_a_database_another_process_holds_is_never_moved(self):
        before = self.snapshot()
        with contextlib.closing(sqlite3.connect(self.at("/var/lib/PREFIX/gateway.db"))) as db:
            db.execute("BEGIN")
            db.execute("SELECT * FROM sample").fetchall()
            done = self.run_script()
        self.assertEqual(done.returncode, 1)
        self.assertRegex(done.stderr, "could not checkpoint gateway.db.*serves again")
        self.assert_put_back(before)

    def test_a_refused_start_and_a_termination_put_the_old_unit_back(self):
        before = self.snapshot()
        refused = self.state / f"fail-start-{self.hub_unit}"
        refused.touch()
        self.assertRegex(self.run_script().stderr, f"start {self.hub_unit} failed.*serves again")
        self.assert_put_back(before)
        refused.unlink()
        self.commit = None
        with subprocess.Popen(self.command(timeout="30"), env=self.environ(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as run:
            deadline = time.monotonic() + 20
            while not self.active(self.hub_unit) and time.monotonic() < deadline:
                time.sleep(0.02)
            run.send_signal(signal.SIGTERM)
            _, error = run.communicate(timeout=20)
        self.assertEqual(run.returncode, 1)
        self.assertRegex(error, "interrupted by SIGTERM.*serves again")
        self.assert_put_back(before)


class PrefixedMoveTests(MoveTests):
    """A coexisting Hub (`ORBIT_NAME_PREFIX=orbit-alt`) moves only its own names."""

    prefix = "orbit-alt"

    def test_the_default_hub_beside_it_is_never_touched(self):
        for path in ("/etc/orbit/gateway.env", "/var/lib/orbit/gateway.db", "/opt/orbit-gateway/current"):
            file = self.root / path.lstrip("/")
            file.parent.mkdir(parents=True)
            file.write_text("the other Hub")
        self.migrate()
        for path in ("/etc/orbit", "/var/lib/orbit", "/opt/orbit-gateway"):
            self.assertEqual(len(list((self.root / path.lstrip("/")).iterdir())), 1)
        self.assertFalse((self.root / "opt/orbit-hub").exists())
        self.assertNotIn(" orbit-gateway.service", self.log())


if __name__ == "__main__":
    unittest.main()
