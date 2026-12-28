#!/usr/bin/env bash
# Tests of the builds orbit-runtime-refresh keeps: the shared read-only agent folder in every guest, the one-time conversion
# of a node that has its own (also cut off at every step), what `collect` deletes and what holds it back, and the ceiling of
# two builds. The real script runs over one folder per guest, with a fake incus and systemctl and one link per process.
#   bash dev/fanout/tests/builds.test.sh
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)

python3 - "$HERE" <<'PY'
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = Path(sys.argv[1])
NODES = ("app-dev", "app-prod")
SECRET = "token=synthetic-secret"

# Fakes: `incus` runs a guest's command with /opt and /proc in the guest's folder, and turns its device into a link.
INCUS = r'''#!/usr/bin/python3 -IS
import fcntl, json, os, pathlib, signal, sys
box = pathlib.Path(os.environ["BOX"])
argv = sys.argv[1:]
with open(box / "calls", "a") as log:
    log.write(" ".join(argv[:5]).split("\n")[0] + "\n")
count = len((box / "calls").read_text().splitlines())
def cut(when):
    # The script dies at its n-th call, before or after the call did its work.
    if os.environ.get("CUT") == f"{when}{count}":
        os.kill(os.getppid(), signal.SIGKILL)
        sys.exit(1)
cut("before")
if argv[0] == "exec":
    guest = argv[1]
    home = box / guest
    command = [a.replace("/opt/", f"{home}/opt/").replace("/proc/", f"{home}/proc/") for a in argv[3:]]
    pid = os.fork()
    if not pid:
        os.execvpe(command[0], command, {**os.environ, "GUEST": guest})
    code = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
    cut("after")
    sys.exit(code)
turn = open(box / "turn", "w")
fcntl.flock(turn, fcntl.LOCK_EX)
state = json.loads((box / "devices").read_text())
def mountinfo(guest):
    lines = [f"1 0 0:1 /x {box}/{guest}{d['path']} {'ro' if d.get('readonly') == 'true' and not (box / 'writable').exists() else 'rw'},relatime - zfs x rw\n"
             for d in state[guest].values() if d["path"].startswith("/opt/")]
    (box / guest / "proc/self/mountinfo").write_text("".join(lines))
if argv[0] == "query":
    print(json.dumps([{"name": g, "expanded_devices": d, "config": {"x": "token=synthetic-secret"}} for g, d in state.items()]))
elif argv[:3] == ["config", "device", "add"]:
    if (box / "no-attach").exists():
        print("Error: token=synthetic-secret", file=sys.stderr)
        sys.exit(1)
    guest, name, kind, *keys = argv[3:]
    state[guest][name] = {"type": kind, **dict(k.split("=", 1) for k in keys)}
    target = box / guest / state[guest][name]["path"][1:]
    if target.exists():
        target.rmdir()  # A mount would hide content: the script must have moved it.
    target.symlink_to(state[guest][name]["source"])
elif argv[:3] == ["config", "device", "remove"]:
    target = box / argv[3] / state[argv[3]].pop(argv[4])["path"][1:]
    target.unlink()
    target.mkdir()
else:
    sys.exit(f"unexpected incus {argv}")
(box / "devices").write_text(json.dumps(state))
for guest in state:
    mountinfo(guest)
cut("after")
'''

# A unit is a file (its enablement); its main process is in pids/<unit>, whose executable is a link in both /proc folders.
SYSTEMCTL = r'''#!/usr/bin/python3 -IS
import os, pathlib, sys
box = pathlib.Path(os.environ["BOX"]); home = box / os.environ["GUEST"]
verb, *args = [a for a in sys.argv[1:] if a not in ("-q", "--value", "-p")]
if verb in ("start", "stop", "restart"):
    with open(box / "log", "a") as log:
        log.write(f"{home.name} {verb} {' '.join(args)}\n")
def pid(unit):
    path = home / "pids" / unit
    return path.read_text() if path.exists() else "0"
def stop(unit):
    if pid(unit) != "0":
        for root in (home, box):
            (root / "proc" / pid(unit) / "exe").unlink()
            (root / "proc" / pid(unit)).rmdir()
        (home / "pids" / unit).unlink()
def start(unit):
    if pid(unit) != "0" or unit.endswith(".socket"):
        return
    name = unit.removesuffix(".service")
    folder, binary = ("orbit-agent", "orbit-agent") if name in ("orbit-agent", "orbit-proxy") else ("orbit-runtime", name)
    exe = os.path.realpath(home / "opt" / folder / "current/bin" / binary)
    if not os.access(exe, os.X_OK):
        sys.exit(1)
    new = str(max([100, *(int(p.name) for p in (box / "proc").iterdir())]) + 1)
    while True:
        try:
            (box / "proc" / new).mkdir()
            break
        except FileExistsError:
            new = str(int(new) + 1)
    (home / "proc" / new).mkdir()
    for root in (home, box):
        (root / "proc" / new / "exe").symlink_to(exe)
    (home / "pids" / unit).write_text(new)
full = lambda u: u if "." in u else u + ".service"
if verb == "show":
    unit = full(args[1])
    print(pid(unit) if args[0] == "MainPID" else "loaded" if (home / "units" / unit).exists() else "not-found")
elif verb == "is-enabled":
    sys.exit(0 if (home / "units" / full(args[0])).exists() else 1)
elif verb == "is-active":
    sys.exit(0 if pid(full(args[0])) != "0" else 3)
else:
    for unit in map(full, args):
        if verb != "start":
            stop(unit)
        if verb != "stop":
            start(unit)
'''


class BuildsTest(unittest.TestCase):
    OLD, NOW = "aaaaaaaaaaaa", "bbbbbbbbbbbb"

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.make(Path(folder.name))

    def make(self, box):
        self.box = box
        self.rt, self.ag = box / "srv/orbit-runtime", box / "srv/orbit-agent"
        for path in ("bin", "proc", "release", "srv/orbit-runtime/cache", "srv/orbit-agent"):
            (box / path).mkdir(parents=True)
        for name, body in {"incus": INCUS, "systemctl": SYSTEMCTL, "chown": "#!/bin/sh\n"}.items():
            self.executable(box / "bin" / name, body)
        self.executable(self.rt / "cache/nats-server", "nats")
        (box / "hub.service").touch()
        script = (HERE / "orbit-runtime-refresh").read_text()
        for old, new in {
            "\nRT=/srv/orbit-runtime\n": f"\nRT={self.rt}\n", "\nAG=/srv/orbit-agent\n": f"\nAG={self.ag}\n",
            "\nSRC=/srv/workspace/target/release\n": f"\nSRC={box}/release\n",
            "\nGW_UNIT=/etc/systemd/system/orbit-hub.service\n": f"\nGW_UNIT={box}/hub.service\n",
            "\nPENDING=/var/lib/orbit/nested-fleet-runtime.pending\n": f"\nPENDING={box}/pending\n",
            "\nLOCK=/run/lock/orbit-runtime-refresh.lock\n": f"\nLOCK={box}/lock\n",
            'NATS="$RT/cache/nats-server-v$NATS_VERSION"': 'NATS="$RT/cache/nats-server"',
            '\nPROC = "/proc"\n': f'\nPROC = "{box}/proc"\n', "\nDRAIN_WAIT = 60\n": "\nDRAIN_WAIT = 0\n",
            "1000000, 1000000": f"{os.getuid()}, {os.getgid()}",
        }.items():
            self.assertEqual(script.count(old), 1, old)
            script = script.replace(old, new)
        (box / "refresh").write_text(script)
        (self.ag / "0ld000000001").mkdir()  # Not hex: such a folder is no build and is never touched.
        self.outer(self.OLD)
        self.outer(self.NOW)
        devices = {"gateway": {"runtime": self.device("runtime"), "agent": self.device("agent")}}
        for guest, units in {"gateway": ("nats-server.service", "orbit-hub.service"),
                             **dict.fromkeys(NODES, ("orbit-agent.service", "orbit-proxy.socket", "orbit-proxy.service"))}.items():
            for path in ("opt", "proc/self", "pids", "units"):
                (box / guest / path).mkdir(parents=True)
            for unit in units:
                (box / guest / "units" / unit).touch()
            devices.setdefault(guest, {})
        (box / "gateway/opt/orbit-runtime").symlink_to(self.rt)
        (box / "gateway/opt/orbit-agent").symlink_to(self.ag)
        for node in NODES:
            self.local(node, self.OLD, self.NOW)
        self.set_devices(devices)
        for guest in ("gateway", *NODES):
            self.start(guest)
        (box / "log").write_text("")

    def executable(self, path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body)
        path.chmod(0o755)

    def outer(self, name, agent=None, hub=None):
        for root, files in ((self.rt, {"orbit-hub": hub or f"hub {name}", "nats-server": "nats"}),
                            (self.ag, {"orbit-agent": agent or f"agent {name}"})):
            for file, body in files.items():
                self.executable(root / name / "bin" / file, body)
            self.link(root, name)

    def local(self, node, *names):
        root = self.box / node / "opt/orbit-agent"
        for name in names:
            self.executable(root / name / "bin/orbit-agent", f"agent {name}")
        self.link(root, names[-1])

    def link(self, root, name):
        (root / "current").unlink(missing_ok=True)
        (root / "current").symlink_to(name)

    def device(self, name, **change):
        source = self.rt if name == "runtime" else self.ag
        return {"type": "disk", "source": str(source), "path": f"/opt/orbit-{name}", "readonly": "true", "shift": "false", **change}

    def set_devices(self, devices):
        (self.box / "devices").write_text(json.dumps(devices))

    def devices(self):
        return json.loads((self.box / "devices").read_text())

    def env(self, **extra):
        return {**os.environ, "BOX": str(self.box), "PATH": f"{self.box}/bin:{os.environ['PATH']}", **extra}

    def start(self, guest, *units):
        units = units or [u.name for u in (self.box / guest / "units").iterdir()]
        subprocess.run([self.box / "bin/systemctl", "restart", *units], env=self.env(GUEST=guest), check=True)

    def refresh(self, *args, code=0, **env):
        (self.box / "calls").write_text("")
        done = subprocess.run(["bash", self.box / "refresh", *args], env=self.env(**env), capture_output=True, text=True)
        self.assertNotIn(SECRET, done.stdout + done.stderr)
        if code is not None:
            self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        return done.stdout if code == 0 else done.stderr

    def publish(self, hub="hub", agent="agent", code=0):
        self.executable(self.box / "release/orbit-hub", hub)
        self.executable(self.box / "release/orbit-agent", agent)
        out = self.refresh(code=code)
        return out if code else (os.readlink(self.rt / "current"), os.readlink(self.ag / "current"))

    def log(self):
        lines = (self.box / "log").read_text().splitlines()
        (self.box / "log").write_text("")
        return lines

    def held(self, root):
        return {p.name for p in root.iterdir() if len(p.name) == 12 and not p.name.startswith("0ld")}

    def exe(self, guest, unit):
        pid = (self.box / guest / "pids" / f"{unit}.service").read_text()
        return self.box / "proc" / pid / "exe"

    def runs(self, guest, unit):
        return Path(os.readlink(self.exe(guest, unit))).relative_to(self.box.resolve()).as_posix()

    def drain(self, build, root=None):
        """A process of no unit, such as a draining proxy child, that runs the build."""
        path = self.box / "proc/9000"
        path.mkdir()
        (path / "exe").symlink_to((root or self.ag) / build / "bin" / ("orbit-agent" if root in (None, self.ag) else "nats-server"))
        return path

    def end(self, path):
        shutil.rmtree(path)

    def backup(self, node):
        return self.box / node / "opt/orbit-agent.local"

    def assert_shared(self, build=NOW):
        for node in NODES:
            self.assertEqual(self.devices()[node]["agent"], self.device("agent"))
            for unit in ("orbit-agent", "orbit-proxy"):
                self.assertEqual(self.runs(node, unit), f"srv/orbit-agent/{build}/bin/orbit-agent")

    def converted(self):
        self.refresh("agents")
        self.assertEqual(self.refresh("collect"), "")
        self.log()

    # ---- the conversion

    def test_conversion_keeps_the_own_folder_until_the_fleet_is_collected(self):
        out = self.refresh("agents", *NODES).splitlines()
        self.assertEqual(sorted(l for l in out if l.startswith("converted")), ["converted app-dev", "converted app-prod"])
        self.assert_shared()
        for node in NODES:
            self.assertTrue((self.backup(node) / "current/bin/orbit-agent").exists())
        self.log()
        # Unfinished until the collection, with nothing restarted again.
        self.assertEqual(sorted(self.refresh("agents").split("\n")), ["", "converted app-dev", "converted app-prod"])
        self.assertEqual([l for l in self.log() if " start " not in l], [])
        self.executable(self.ag / ".gone-cccccccccccc/bin/orbit-agent", "half deleted")
        self.assertEqual(self.refresh("collect"), "")
        self.assertFalse(list(self.ag.glob(".gone-*")))
        for node in NODES:
            self.assertEqual([p.name for p in (self.box / node / "opt").iterdir()], ["orbit-agent"])
        self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.NOW}, {self.NOW}))
        self.assertTrue((self.ag / "0ld000000001").is_dir())
        # Then no run changes anything.
        for _ in range(2):
            self.assertEqual(self.refresh("agents") + self.refresh("collect"), "")
        self.assertEqual(self.log(), [])

    def test_a_conversion_cut_off_before_any_step_finishes_on_the_retry(self):
        self.cut_conversion("before")

    def test_a_conversion_cut_off_after_any_step_finishes_on_the_retry(self):
        self.cut_conversion("after")

    def cut_conversion(self, when):
        # One node, so the calls have one order. Each round starts from a new fleet.
        step = 0
        while True:
            step += 1
            with self.subTest(when=when, step=step), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                self.refresh("agents", "app-dev", code=None, CUT=f"{when}{step}")
                done = len((self.box / "calls").read_text().splitlines()) < step
                tree = self.backup("app-dev")
                if not tree.exists():
                    tree = self.box / "app-dev/opt/orbit-agent"
                    self.assertNotIn("agent", self.devices()["app-dev"])
                self.assertEqual({p.name for p in tree.iterdir()}, {self.OLD, self.NOW, "current"}, "the own folder is whole")
                self.refresh("agents")
                self.assert_shared()
                self.assertTrue((self.backup("app-dev") / "current/bin/orbit-agent").exists())
                self.assertEqual(self.refresh("collect"), "")
                self.assertFalse(self.backup("app-dev").exists())
            if done:
                break
        self.assertGreater(step, 5)

    def test_a_collection_cut_off_at_any_step_finishes_on_the_retry(self):
        step = 0
        while True:
            step += 1
            with self.subTest(step=step), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                self.refresh("agents")
                self.refresh("collect", code=None, CUT=f"after{step}")
                done = len((self.box / "calls").read_text().splitlines()) < step
                self.refresh("agents")
                self.assertEqual(self.refresh("collect"), "")
                self.assert_shared()
                self.assertEqual(self.held(self.ag), {self.NOW})
                self.assertEqual([p.name for p in (self.box / "app-dev/opt").iterdir()], ["orbit-agent"])
            if done:
                break

    def test_a_failed_conversion_puts_the_own_folder_back(self):
        for marker, words in (("no-attach", "cannot attach the agent device"), ("writable", "is not mounted read-only")):
            with self.subTest(marker):
                (self.box / marker).touch()
                error = self.refresh("agents", code=1)
                for node in NODES:
                    self.assertIn(f"{node}: ", error)
                    self.assertEqual(self.devices()[node], {})
                    self.assertFalse(self.backup(node).exists())
                    for unit in ("orbit-agent", "orbit-proxy"):
                        self.assertEqual(self.runs(node, unit), f"{node}/opt/orbit-agent/{self.NOW}/bin/orbit-agent")
                self.assertIn(words, error)
                self.assertIn("its own /opt/orbit-agent is back", error)
                (self.box / marker).unlink()
        self.refresh("agents")
        self.assert_shared()

    def test_a_folder_an_earlier_orbit_agent_wrote_after_a_cut_conversion_is_the_newer_one(self):
        own = self.box / "app-dev/opt/orbit-agent"
        own.rename(self.backup("app-dev"))
        self.local("app-dev", "cccccccccccc")
        self.refresh("agents")
        self.assertEqual(os.readlink(self.backup("app-dev") / "current"), "cccccccccccc")
        # One that is itself incomplete never replaces the whole folder.
        own = self.box / "app-prod/opt"
        shutil.rmtree(self.backup("app-prod"))
        (own / "orbit-agent").unlink()
        self.set_devices({**self.devices(), "app-prod": {}})
        self.local("app-prod", self.NOW)
        (own / "orbit-agent").rename(self.backup("app-prod"))
        self.executable(own / "orbit-agent/dddddddddddd/bin/.orbit-agent.new", "half")
        self.refresh("agents")
        self.assertEqual(os.readlink(self.backup("app-prod") / "current"), self.NOW)
        self.assert_shared()

    def test_a_node_that_is_not_joined_yet_only_gets_the_mount(self):
        shutil.rmtree(self.box / "app-dev/opt/orbit-agent")
        units = [unit.name for unit in (self.box / "app-dev/units").iterdir()]
        subprocess.run([self.box / "bin/systemctl", "stop", *units], env=self.env(GUEST="app-dev"), check=True)
        for unit in units:
            (self.box / "app-dev/units" / unit).unlink()
        self.assertEqual(self.refresh("agents", "app-dev"), "")
        self.assertEqual(self.devices()["app-dev"], {"agent": self.device("agent")})

    def test_a_wrong_mount_is_refused_before_anything_stops(self):
        self.converted()
        right = self.devices()
        no_shift = self.device("agent")
        del no_shift["shift"]
        for wrong in ({"agent": self.device("agent", readonly="false")}, {"agent": self.device("agent", source="/srv/other")},
                      {"agent": self.device("agent", shift="true")}, {"agent": no_shift},
                      {"agent": self.device("agent", path="/opt/x")}, {"other": self.device("agent")}):
            with self.subTest(wrong):
                self.set_devices({**right, "app-dev": wrong})
                for args in (("agents",), ("collect",)):
                    self.assertIn("app-dev: its agent device is not", self.refresh(*args, code=1))
                before = os.readlink(self.ag / "current")
                self.assertIn("app-dev: its agent device is not", self.publish(agent="next", code=1))
                self.assertEqual((os.readlink(self.ag / "current"), self.log()), (before, []))

    # ---- agents

    def test_only_a_stale_agent_restarts_and_reports_when_it_had_stopped(self):
        self.converted()
        self.outer("cccccccccccc")
        self.link(self.rt, self.NOW)
        out = self.refresh("agents").splitlines()
        self.assertEqual([l.split()[:2] for l in out], [["switched", n] for n in NODES])
        self.assertRegex(out[0].split()[2], r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{9}Z$")
        self.assertEqual(self.runs("app-dev", "orbit-agent"), "srv/orbit-agent/cccccccccccc/bin/orbit-agent")
        # The proxy hands over in the role converge, never here.
        self.assertEqual(self.runs("app-dev", "orbit-proxy"), f"srv/orbit-agent/{self.NOW}/bin/orbit-agent")
        self.assertFalse([l for l in self.log() if "proxy" in l])

    # ---- the collection

    def test_a_build_that_anything_still_runs_stays(self):
        for stale, guest, unit in (("agent", "app-dev", "orbit-agent"), ("agent", "app-prod", "orbit-proxy"),
                                   ("runtime", "gateway", "nats-server"), ("runtime", "gateway", "orbit-hub")):
            with self.subTest(unit), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                self.refresh("agents")
                root = self.ag if stale == "agent" else self.rt
                exe = self.exe(guest, unit)
                name = Path(os.readlink(exe)).name
                for link in (exe, self.box / guest / "proc" / exe.parent.name / "exe"):
                    link.unlink()
                    link.symlink_to(root / self.OLD / "bin" / name)
                # `current` names the new build in every guest, and an equal file elsewhere is not the current one either.
                self.assertIn(f"{guest}: the check of its running binaries failed: {unit} does not run the current build",
                              self.refresh("collect", code=1))
                self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.OLD, self.NOW},) * 2)
                self.assertEqual(self.backup("app-dev").exists(), guest == "app-dev")

    def test_evidence_that_cannot_be_read_keeps_every_build(self):
        self.refresh("agents")
        pid = self.box / "app-prod/pids/orbit-proxy.service"
        saved = pid.read_text()
        pid.write_text("0")
        self.assertIn("app-prod: the check of its running binaries failed: orbit-proxy has no main process", self.refresh("collect", code=1))
        pid.write_text(saved)
        exe = self.box / "app-prod/proc" / saved / "exe"
        target = os.readlink(exe)
        exe.unlink()
        self.assertIn("cannot read the executable of orbit-proxy", self.refresh("collect", code=1))
        exe.symlink_to(target)
        # A process of no unit whose executable cannot be read could run any build. A zombie runs none.
        other = self.box / "proc/9001"
        other.mkdir()
        (other / "stat").write_text("9001 (orbit) agent) S 1")
        self.assertIn("cannot read the executable of process 9001", self.refresh("collect", code=1))
        self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.OLD, self.NOW},) * 2)
        (other / "stat").write_text("9001 (orbit) agent) Z 1")
        self.assertEqual(self.refresh("collect"), "")
        self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.NOW},) * 2)

    def test_a_draining_proxy_defers_only_its_build_until_it_ends(self):
        self.refresh("agents")
        child = self.drain(self.OLD)
        for _ in range(2):
            self.assertEqual(self.refresh("collect"), f"deferred {self.ag}/{self.OLD}\n")
        self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.OLD, self.NOW}, {self.NOW}))
        self.end(child)
        self.assertEqual(self.refresh("collect"), "")
        self.assertEqual(self.held(self.ag), {self.NOW})

    def test_a_pending_publish_protects_its_builds_and_a_malformed_one_all(self):
        self.refresh("agents")
        pending = self.box / "pending"
        sha = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()
        record = {"commit": "c", "gateway_sha256": sha(self.rt / self.OLD / "bin/orbit-hub"),
                  "agent_sha256": sha(self.ag / self.OLD / "bin/orbit-agent")}
        for bad in ("{", "[]", "{}", json.dumps({**record, "gateway_sha256": SECRET})):
            pending.write_text(bad)
            self.assertIn("cannot read the pending publish", self.refresh("collect", code=1))
        pending.unlink()
        pending.symlink_to(self.box / "elsewhere")
        self.assertIn("cannot read the pending publish", self.refresh("collect", code=1))
        self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.OLD, self.NOW},) * 2)
        pending.unlink()
        pending.write_text(json.dumps(record))
        self.assertEqual(self.refresh("collect"), f"deferred {self.rt}/{self.OLD}\ndeferred {self.ag}/{self.OLD}\n")
        pending.unlink()
        self.assertEqual(self.refresh("collect"), "")

    def test_links_in_a_folder_are_no_builds(self):
        self.converted()
        outside = self.box / "outside"
        self.executable(outside / "bin/orbit-agent", "x")
        (self.ag / "eeeeeeeeeeee").symlink_to(outside)
        self.assertEqual(self.refresh("collect"), "")
        self.assertTrue((outside / "bin/orbit-agent").exists() and (self.ag / "eeeeeeeeeeee").is_symlink())

    # ---- a publish

    def test_the_first_publish_of_an_earlier_orbit_agent_changes_no_mount(self):
        self.outer("cccccccccccc")  # Three builds, as that agent kept. The guests and the Hub run the second one.
        self.link(self.ag, self.NOW)
        self.link(self.rt, self.NOW)
        rt, ag = self.publish()
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({self.NOW, rt}, {self.NOW, ag}))
        for node in NODES:
            self.assertEqual(self.devices()[node], {})
            self.assertEqual({p.name for p in (self.box / node / "opt/orbit-agent").iterdir()}, {self.OLD, self.NOW, "current"})
        self.assertFalse([l for l in self.log() if l.startswith("app-")])
        # That agent then writes the build into the guests' own folders. The next one converts and collects.
        for node in NODES:
            self.executable(self.box / node / "opt/orbit-agent" / ag / "bin/orbit-agent", "agent")
            self.link(self.box / node / "opt/orbit-agent", ag)
            self.start(node)
        self.refresh("agents")
        self.assert_shared(ag)
        self.assertEqual(self.refresh("collect"), "")
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))

    def test_a_hub_only_publish_moves_an_unchanged_nats_server(self):
        self.converted()
        agent = (self.ag / self.NOW / "bin/orbit-agent").read_text()
        rt, ag = self.publish(hub="next hub", agent=agent)
        for unit in ("nats-server", "orbit-hub"):
            self.assertEqual(self.runs("gateway", unit), f"srv/orbit-runtime/{rt}/bin/{unit}")
        self.refresh("agents")
        for node in NODES:
            self.start(node, "orbit-proxy")
        self.assertEqual(self.refresh("collect"), "")
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))

    def test_a_third_build_is_refused_while_the_predecessor_is_in_use(self):
        self.converted()
        _, second = self.publish(agent="second")
        self.refresh("agents")
        for node in NODES:
            self.start(node, "orbit-proxy")
        child = self.drain(self.NOW)
        self.log()
        rt = os.readlink(self.rt / "current")
        error = self.publish(hub="third", agent="third", code=1)
        self.assertIn(f"{self.ag} already holds", error)
        self.assertIn("no third build", error)
        self.assertEqual((os.readlink(self.ag / "current"), os.readlink(self.rt / "current")), (second, rt))
        self.assertEqual((self.held(self.ag), self.log()), ({self.NOW, second}, []))
        self.assertFalse(list(self.ag.glob(".stage-*")) + list(self.rt.glob(".stage-*")))
        self.end(child)
        _, third = self.publish(hub="third", agent="third")
        self.assertEqual(self.held(self.ag), {second, third})

    def test_a_publish_that_nothing_ever_ran_gives_way_to_the_next(self):
        self.converted()
        self.publish(hub="broken", agent="broken")
        _, fixed = self.publish(hub="fixed", agent="fixed")
        self.assertEqual(self.held(self.ag), {self.NOW, fixed})

    def test_units_a_failed_deploy_left_behind_move_before_the_next_publish(self):
        self.converted()
        _, second = self.publish(agent="second")
        self.refresh("agents")  # The role converge that moves the proxies never ran.
        _, third = self.publish(agent="third")
        self.assertEqual(self.held(self.ag), {second, third})
        for node in NODES:
            self.assertEqual(self.runs(node, "orbit-proxy"), f"srv/orbit-agent/{second}/bin/orbit-agent")

    def test_an_unknown_mode_changes_nothing(self):
        self.assertIn("usage", self.refresh("share", code=2))
        self.assertEqual(self.log(), [])


def run(test):
    result = unittest.TestResult()
    test.run(result)
    problems = [text for _, text in result.failures + result.errors]
    print("FAIL" if problems else "ok  ", test.id().rsplit(".", 1)[-1], *problems, sep="  ", flush=True)
    return not problems


# Every test has its own folder and waits for its own processes, so they run side by side.
with ThreadPoolExecutor(max_workers=min(8, 2 * (os.cpu_count() or 1))) as pool:
    passed = list(pool.map(run, unittest.defaultTestLoader.loadTestsFromTestCase(BuildsTest)))
sys.exit(0 if passed and all(passed) else 1)
PY
