#!/usr/bin/env bash
# Tests of the builds orbit-runtime-refresh keeps: the shared read-only agent folder in every guest, the one-time conversion
# of a node that has its own (also cut off at every step), what `collect` deletes and what holds it back, the ceiling of two
# builds with the last proved one always kept, a clone's `runtime` after a publish was cut off, and the message bus beside NATS:
# its start, and the return to the runtime before it when that fails. The real script runs over
# one folder per guest, with a fake incus, systemctl and fleet tool and one link per process.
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
HUB = "gateway"
HUB_SHA = "gateway_sha256"
SECRET = "token=synthetic-secret"

# Fakes, in shell where a test calls them often. `incus` runs a guest's command with /opt and /proc in the guest's folder,
# and DEVICES turns its device into a link.
INCUS = r'''#!/bin/bash
call="${*:1:5}"
echo "${call%%$'\n'*}" >>"$BOX/calls"
[ -z "${CUT:-}" ] || count=$(wc -l <"$BOX/calls")
# The script dies at its n-th call, before or after the call did its work.
cut() { if [ -n "${CUT:-}" ] && [ "$CUT" = "$1$count" ]; then kill -9 "$PPID"; exit 1; fi; }
cut before
if [ "$1" = exec ]; then
  home=$BOX/$2 argv=()
  for arg in "${@:4}"; do arg=${arg//\/opt\//$home/opt/}; argv+=("${arg//\/proc\//$home/proc/}"); done
  GUEST=$2 "${argv[@]}"
else
  "$BOX/bin/devices" "$@"
fi
code=$?
cut after
exit $code
'''

DEVICES = r'''#!/usr/bin/python3 -IS
import fcntl, json, os, pathlib, sys
box = pathlib.Path(os.environ["BOX"])
argv = sys.argv[1:]
turn = open(box / "turn", "w")
fcntl.flock(turn, fcntl.LOCK_EX)
state = json.loads((box / "devices").read_text())
def mountinfo(guest):
    lines = [f"1 0 0:1 /x {box}/{guest}{d['path']} {'ro' if d.get('readonly') == 'true' and (guest == 'gateway' or not (box / 'writable').exists()) else 'rw'},relatime - zfs x rw\n"
             for d in state[guest].values() if d["path"].startswith("/opt/")]
    # In one step: the other node reads its own while this one changes.
    (box / guest / "proc/self/new").write_text("".join(lines))
    (box / guest / "proc/self/new").rename(box / guest / "proc/self/mountinfo")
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
'''

# A unit is a file (its enablement); its main process is in pids/<unit>, whose executable is a link in both /proc folders.
SYSTEMCTL = r'''#!/bin/bash
shopt -s nullglob
home=$BOX/$GUEST args=()
for arg in "${@:2}"; do case "$arg" in -q | --value | -p) ;; *) args+=("$arg") ;; esac; done
case "$1" in start | stop | restart) echo "$GUEST $1 ${args[*]}" >>"$BOX/log" ;; esac
full() { case "$1" in *.*) unit=$1 ;; *) unit=$1.service ;; esac; }
pid() { if [ -e "$home/pids/$1" ]; then pid=$(<"$home/pids/$1"); else pid=0; fi; }
stop() {
  pid "$1"
  [ "$pid" != 0 ] || return 0
  [ "$1" != orbit-bus.service ] || rm -rf "$BOX/run/orbit-bus"
  rm -f "$home/proc/$pid/environ"
  rm "$home/proc/$pid/exe" "$BOX/proc/$pid/exe" "$home/pids/$1" && rmdir "$home/proc/$pid" "$BOX/proc/$pid"
}
start() {
  pid "$1"
  [ "$pid" = 0 ] || return 0
  case "$1" in
    *.socket) return 0 ;;
    orbit-agent.service | orbit-proxy.service) exe=orbit-agent/current/bin/orbit-agent ;;
    *) exe=orbit-runtime/current/bin/${1%.service} ;;
  esac
  exe=$(readlink -f "$home/opt/$exe") && [ -x "$exe" ] || exit 1
  # `only` names a unit and the one build it still starts from.
  if [ -e "$BOX/only" ]; then
    read -r unit build <"$BOX/only"
    if [ "$1" = "$unit" ] && [ "$(basename "${exe%/bin/*}")" != "$build" ]; then exit 1; fi
  fi
  if [ "$1" = orbit-bus.service ]; then
    # As systemd: its folder in memory, then what the unit runs before the server. A new start makes both again.
    [ "$(<"$exe")" != "bus $(cat "$BOX/bus-fails" 2>/dev/null)" ] || exit 1
    rm -rf "$BOX/run/orbit-bus"; mkdir -m 700 -p "$BOX/run/orbit-bus"
    before=$(sed -n 's/^ExecStartPre=+//p' "$BOX/orbit-bus.service") && [ -n "$before" ] || exit 1
    $before || exit 1
  fi
  # A new process has the highest number. From 8000 on are the processes of no unit.
  # The lock keeps two nodes from the same number: not every mkdir fails on a folder made at the same moment.
  exec 8>"$BOX/pid-turn"; flock 8
  pid=100
  for p in "$BOX"/proc/*; do p=${p##*/}; if [ "$p" -lt 8000 ] && [ "$p" -gt "$pid" ]; then pid=$p; fi; done
  pid=$((pid + 1))
  mkdir "$BOX/proc/$pid" "$home/proc/$pid"
  exec 8>&-
  ln -s "$exe" "$home/proc/$pid/exe"
  ln -s "$exe" "$BOX/proc/$pid/exe"
  # As its EnvironmentFile: what the file holds at the start, whatever is written to it later.
  [ "$1" != orbit-hub.service ] || tr '\n' '\0' <"$BOX/hub.env" >"$home/proc/$pid/environ"
  printf %s "$pid" >"$home/pids/$1"
}
case "$1" in
  show)
    full "${args[1]}"
    if [ "${args[0]}" = MainPID ]; then pid "$unit"; echo "$pid"; elif [ -e "$home/units/$unit" ]; then echo loaded; else echo not-found; fi ;;
  is-enabled) full "${args[0]}"; [ -e "$home/units/$unit" ] ;;
  enable | disable) [ "${args[*]}" = orbit-bus.service ] ;;
  daemon-reload) if [ -e "$BOX/orbit-bus.service" ]; then touch "$home/units/orbit-bus.service"; else rm -f "$home/units/orbit-bus.service"; fi ;;
  is-active) full "${args[0]}"; pid "$unit"; [ "$pid" != 0 ] || exit 3 ;;
  *)
    for unit in "${args[@]}"; do
      full "$unit"
      [ "$1" = start ] || stop "$unit" || exit 1
      [ "$1" = stop ] || start "$unit" || exit 1
    done ;;
esac
'''

# The role converge moves a proxy by a handover: a new process on current, and the old one drains (forever with `drains`).
# Its check, as `check`, needs every agent on current. Both fail where fleet-fails exists.
FLEET = r'''#!/usr/bin/python3 -IS
import os, pathlib, sys
box = pathlib.Path(os.environ["BOX"])
with open(box / "log", "a") as log:
    log.write(f"fleet {sys.argv[1]}\n")
if (box / "fleet-fails").exists():
    sys.exit("token=synthetic-secret")
now = os.path.realpath(box / "srv/orbit-agent/current/bin/orbit-agent")
for node in ("app-dev", "app-prod"):
    pids = box / node / "pids"
    exe = lambda unit: box / "proc" / (pids / f"{unit}.service").read_text() / "exe"
    if os.readlink(exe("orbit-agent")) != now:
        sys.exit(1)
    if sys.argv[1] != "converge" or os.readlink(exe("orbit-proxy")) == now:
        continue
    old = exe("orbit-proxy").parent
    if (box / "drains").exists():
        (box / "proc" / f"8{old.name}").mkdir()
        (box / "proc" / f"8{old.name}" / "exe").symlink_to(os.readlink(old / "exe"))
    for root in (box, box / node):
        (root / "proc" / old.name / "exe").unlink()
        (root / "proc" / old.name / "exe").symlink_to(now)
'''

# The inner Hub's API. A Hub that has the bus migrates the database between its first answer and its second one.
CURL = r'''#!/bin/bash
hub=$(readlink "$BOX/proc/$(cat "$BOX/$GUEST/pids/orbit-hub.service" 2>/dev/null)/exe") || exit 7
data=$BOX/state/hub.db
environ=$BOX/$GUEST/proc/$(cat "$BOX/$GUEST/pids/orbit-hub.service")/environ
case "${*: -1}" in
  */hub/status)
    if [ -e "$BOX/no-database" ]; then echo '{"data": {"database_ok": false}}'; exit 0; fi
    if grep -q bus-config "$hub" && ! grep -q migrated "$data"; then
      echo '{"data": {"database_ok": false}}'; echo migrated >>"$data"; exit 0
    fi
    # A Hub on the bus needs no NATS, so it says nothing of it.
    if grep -q bus-config "$hub"; then echo '{"data": {"database_ok": true}}'; exit 0; fi
    nats=false
    if [ -e "$BOX/$GUEST/pids/nats-server.service" ] && [ ! -e "$BOX/no-nats" ]; then nats=true; fi
    echo "{\"data\": {\"database_ok\": true, \"nats_connected\": $nats}}" ;;
  # As node:whoami: the origin the running Hub started with, or none.
  */nodes/whoami)
    url=$(tr '\0' '\n' <"$environ" | sed -n 's/^ORBIT_HUB_URL=//p' | tail -n 1)
    echo "{\"data\": {\"node\": \"app-dev\"${url:+, \"hub_url\": \"$url\"}}}" ;;
  */realtime)
    if [ -e "$BOX/$GUEST/pids/orbit-bus.service" ] && [ ! -e "$BOX/no-bus" ]; then
      echo '{"data": {"bus": {"endpoints": ["quic://10.232.2.11:4470"], "root": "token=synthetic-secret"}}}'
    else
      echo '{"data": {"bus": null}}'
    fi ;;
  *) exit 22 ;;
esac
'''

# A Hub that has the message bus. Its config is a secret, and so may be what it says when it refuses. The markers `bus-fails`
# and `no-config` name the one build that fails.
BUS_HUB = r'''#!/bin/sh
# {name}
[ "$1" = bus-config ] || exit 0
if [ "$(cat "$BOX/no-config" 2>/dev/null)" = "{name}" ] || ! grep -q migrated "$BOX/state/hub.db"; then echo "token=synthetic-secret" | tee /dev/stderr; exit 1; fi
echo "token=synthetic-secret"
'''


class BuildsTest(unittest.TestCase):
    OLD, NOW = "aaaaaaaaaaaa", "bbbbbbbbbbbb"
    STAMP = r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{9}Z$"

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.make(Path(folder.name))

    def make(self, box):
        self.box = box
        self.rt, self.ag = box / "srv/orbit-runtime", box / "srv/orbit-agent"
        for path in ("bin", "proc", "release", "srv/orbit-runtime/cache", "srv/orbit-agent"):
            (box / path).mkdir(parents=True)
        # The script dies in the publish of the first or second folder where CUT_CHOWN says so.
        chown = ('#!/bin/sh\necho x >>"$BOX/chowns"\n'
                 '[ "$(wc -l <"$BOX/chowns")" != "${CUT_CHOWN:-}" ] || kill -9 "$PPID"\n')
        runuser = '#!/bin/sh\n[ "$1 $2 $3" = "-u orbit-hub --" ] || exit 1\nshift 3\nexec "$@"\n'
        for name, body in {"incus": INCUS, "devices": DEVICES, "systemctl": SYSTEMCTL, "chown": chown, "fleet": FLEET,
                           "curl": CURL, "runuser": runuser}.items():
            self.executable(box / "bin" / name, body)
        self.executable(self.rt / "cache/nats-server", "nats")
        (box / "hub.service").touch()
        (box / "hub.env").write_text(f"ORBIT_NATS_SEED={SECRET}\n")
        for path, body in {"state/hub.db": "former\n", "nats/nats-auth.conf": "former auth\n", "nats/ws.pem": "former pem\n"}.items():
            (box / path).parent.mkdir(exist_ok=True)
            (box / path).write_text(body)
        script = (HERE / "orbit-runtime-refresh").read_text()
        for old, new in {
            "\nRT=/srv/orbit-runtime\n": f"\nRT={self.rt}\n", "\nAG=/srv/orbit-agent\n": f"\nAG={self.ag}\n",
            "\nSRC=/srv/workspace/target/release\n": f"\nSRC={box}/release\n",
            "\nGW_UNIT=/etc/systemd/system/orbit-hub.service\n": f"\nGW_UNIT={box}/hub.service\n",
            "\nRECORD=/var/lib/orbit/nested-fleet-runtime\n": f"\nRECORD={box}/record\n",
            "\nPENDING=/var/lib/orbit/nested-fleet-runtime.pending\n": f"\nPENDING={box}/pending\n",
            "\nCANDIDATE=/var/lib/orbit/nested-fleet-runtime.candidate\n": f"\nCANDIDATE={box}/candidate\n",
            "\nGW_ENV=/etc/orbit/hub.env\n": f"\nGW_ENV={box}/hub.env\n",
            "\nBUS_UNIT=/etc/systemd/system/orbit-bus.service\n": f"\nBUS_UNIT={box}/orbit-bus.service\n",
            "D=/var/lib/orbit; N=/etc/nats; S=/var/lib/orbit-before": f"D={box}/state; N={box}/nats; S={box}/before",
            "|/run/orbit-bus/bus.json|": f"|{box}/run/orbit-bus/bus.json|", " /run/orbit-bus/bus.json\n": f" {box}/run/orbit-bus/bus.json\n",
            "\nDATABASE_WAIT = 120\n": "\nDATABASE_WAIT = 2\n", "\nBUS_WAIT = 60\n": "\nBUS_WAIT = 0\n",
            "\nFLEET_TOOL=/usr/local/sbin/fanout-fleet\n": f"\nFLEET_TOOL={box}/bin/fleet\n",
            "git -C /srv/workspace -c safe.directory='*' rev-parse HEAD": 'echo "${HEAD:-head}"',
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
        devices = {HUB: {"runtime": self.device("runtime"), "agent": self.device("agent")}}
        for guest, units in {HUB: ("nats-server.service", "orbit-hub.service"),
                             **dict.fromkeys(NODES, ("orbit-agent.service", "orbit-proxy.socket", "orbit-proxy.service"))}.items():
            for path in ("opt", "proc/self", "pids", "units"):
                (box / guest / path).mkdir(parents=True)
            for unit in units:
                (box / guest / "units" / unit).touch()
            devices.setdefault(guest, {})
        (box / HUB / "opt/orbit-runtime").symlink_to(self.rt)
        (box / HUB / "opt/orbit-agent").symlink_to(self.ag)
        for node in NODES:
            self.local(node, self.OLD, self.NOW)
        self.set_devices(devices)
        for guest in (HUB, *NODES):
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
        return {p.name for p in root.iterdir() if len(p.name) == 12 and not p.name.startswith(("0ld", "."))}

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

    def fleet(self, mode):
        subprocess.run([self.box / "bin/fleet", mode], env=self.env(), check=True)

    def prove(self):
        """What follows a publish: the agents, the role converge and the collection."""
        self.refresh("agents")
        self.fleet("converge")
        return self.refresh("collect")

    def digest(self, path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    def names(self, rt, ag):
        """A record or a pending publish of these builds, as the outer orbit-agent writes it."""
        return {"commit": "c", HUB_SHA: self.digest(self.rt / rt / "bin/orbit-hub"),
                "agent_sha256": self.digest(self.ag / ag / "bin/orbit-agent")}

    def record(self, rt, ag):
        (self.box / "record").write_text(json.dumps({**self.names(rt, ag), "runtime_id": rt}))

    def outer_publish(self, hub, agent, code=0, older=False):
        """A publish by the outer orbit-agent: room first (not by one from before the shared mount), then its own pending
        record, then the script."""
        self.executable(self.box / "release/orbit-hub", hub)
        self.executable(self.box / "release/orbit-agent", agent)
        sha = lambda text: hashlib.sha256(text.encode()).hexdigest()
        pending = {"commit": "head", HUB_SHA: sha(hub), "agent_sha256": sha(agent)}
        if not older:
            out = self.refresh("reserve", *NODES, code=code)
            if code:
                return out
            pending["proved"] = json.loads(out)
        (self.box / "pending").write_text(json.dumps(pending))
        return self.publish(hub, agent, code)

    # ---- the conversion

    def test_conversion_keeps_the_own_folder_until_the_fleet_is_collected(self):
        out = self.refresh("agents", *NODES).splitlines()
        self.assertEqual([l.split()[:2] for l in sorted(out)], [["converted", n] for n in NODES])
        self.assertRegex(out[0].split()[2], self.STAMP)
        self.assert_shared()
        for node in NODES:
            self.assertTrue((self.backup(node) / "current/bin/orbit-agent").exists())
        self.log()
        # Unfinished until the collection, with nothing restarted again.
        again = sorted(self.refresh("agents").splitlines())
        self.assertEqual([l.split()[:2] for l in again], [["converted", n] for n in NODES])
        # Each time names a boundary after the old agent's stop, so only a later heartbeat is the new agent's.
        self.assertGreater(again[0].split()[2], sorted(out)[0].split()[2])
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

    def test_a_wrong_mount_of_any_guest_stops_no_unit_of_its_peers(self):
        # The nodes still have their own folders and the same bytes run everywhere: only the devices tell.
        right = self.devices()
        for wrong in ({"readonly": "false"}, {"shift": "true"}, {"source": "/srv/other"}):
            for guest in (HUB, "app-prod"):
                with self.subTest(guest=guest, wrong=wrong):
                    devices = {**right, guest: {**right[guest], "agent": self.device("agent", **wrong)}}
                    self.set_devices(devices)
                    self.assertIn(f"{guest}: its agent device is not", self.refresh("agents", code=1))
                    self.assertEqual((self.devices(), self.log()), (devices, []))
                    self.assertFalse(self.backup("app-dev").exists())
        self.set_devices({**right, HUB: {"runtime": right[HUB]["runtime"]}})
        self.assertIn(f"{HUB}: no agent device", self.refresh("agents", code=1))
        self.assertEqual(self.log(), [])
        self.set_devices(right)
        self.refresh("agents")
        self.assert_shared()

    # ---- agents

    def test_a_kept_runtime_moves_a_nats_of_the_previous_build_once(self):
        # As an earlier publisher left it: only the Hub moved, and NATS has the same bytes in both builds.
        self.converted()
        self.outer("cccccccccccc", agent=f"agent {self.NOW}")
        self.link(self.ag, self.NOW)
        shutil.rmtree(self.ag / "cccccccccccc")
        self.start(HUB, "orbit-hub")
        self.log()
        self.record("cccccccccccc", self.NOW)
        self.assertEqual(self.runs(HUB, "nats-server"), f"srv/orbit-runtime/{self.NOW}/bin/nats-server")
        self.assertEqual(self.refresh("agents"), "moved nats-server\n")
        self.assertEqual(self.log(), [f"{HUB} {verb} nats-server.service" for verb in ("stop", "start")])
        self.assertEqual(self.refresh("collect"), "")
        self.assertEqual(self.held(self.rt), {"cccccccccccc"})
        self.assertEqual(self.refresh("agents") + self.refresh("collect"), "")
        self.assertEqual(self.log(), [])

    def test_only_a_stale_agent_restarts_and_reports_when_it_had_stopped(self):
        self.converted()
        self.outer("cccccccccccc")
        self.link(self.rt, self.NOW)
        out = self.refresh("agents").splitlines()
        self.assertEqual([l.split()[:2] for l in out], [["switched", n] for n in NODES])
        self.assertRegex(out[0].split()[2], self.STAMP)
        self.assertEqual(self.runs("app-dev", "orbit-agent"), "srv/orbit-agent/cccccccccccc/bin/orbit-agent")
        # The proxy hands over in the role converge, never here.
        self.assertEqual(self.runs("app-dev", "orbit-proxy"), f"srv/orbit-agent/{self.NOW}/bin/orbit-agent")
        self.assertFalse([l for l in self.log() if "proxy" in l])

    # ---- the collection

    def test_a_build_that_anything_still_runs_stays(self):
        for stale, guest, unit in (("agent", "app-dev", "orbit-agent"), ("agent", "app-prod", "orbit-proxy"),
                                   ("runtime", HUB, "nats-server"), ("runtime", HUB, "orbit-hub")):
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
                self.assertTrue(self.backup("app-dev").exists() and self.backup("app-prod").exists())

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

    def test_only_a_proved_build_replaces_its_predecessor(self):
        self.refresh("agents")
        pending, record = self.box / "pending", self.box / "record"
        whole = self.names(self.NOW, self.NOW)
        kept = lambda: self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.OLD, self.NOW},) * 2)
        for path in (pending, record):
            for bad in ("{", "[]", "{}", json.dumps({**whole, "runtime_id": self.NOW, HUB_SHA: SECRET})):
                path.write_text(bad)
                self.assertIn(f"cannot read {path}", self.refresh("collect", code=1))
            path.unlink()
            path.symlink_to(self.box / "elsewhere")
            self.assertIn(f"cannot read {path}", self.refresh("collect", code=1))
            path.unlink()
            kept()
        # The outer orbit-agent proves a build by its record: neither an older one nor a publish still pending does.
        self.record(self.OLD, self.OLD)
        self.assertIn("the current build is not proved", self.refresh("collect", code=1))
        self.record(self.NOW, self.NOW)
        pending.write_text(json.dumps(whole))
        self.assertIn("the current build is not proved", self.refresh("collect", code=1))
        kept()
        # A base or clone has no record: the fleet's own check proves the pending publish.
        record.unlink()
        (self.box / "fleet-fails").touch()
        self.assertIn("the fleet is not healthy", self.refresh("collect", code=1))
        self.assertTrue(pending.exists() and self.backup("app-dev").exists())
        kept()
        (self.box / "fleet-fails").unlink()
        self.assertEqual(self.refresh("collect"), "")
        self.assertFalse(pending.exists())
        self.assertEqual((self.held(self.ag), self.held(self.rt)), ({self.NOW},) * 2)

    def test_links_in_a_folder_are_no_builds(self):
        self.converted()
        outside = self.box / "outside"
        self.executable(outside / "bin/orbit-agent", "x")
        (self.ag / "eeeeeeeeeeee").symlink_to(outside)
        self.assertEqual(self.refresh("collect"), "")
        self.assertTrue((outside / "bin/orbit-agent").exists() and (self.ag / "eeeeeeeeeeee").is_symlink())

    # ---- a publish

    def test_a_reserve_prints_one_json_value_also_when_it_fetches_nats(self):
        # The pinned nats-server is not cached yet, only an earlier one: a synthetic archive stands in for the release.
        script = (self.box / "refresh").read_text()
        name = "nats-server-v" + next(l for l in script.splitlines() if l.startswith("NATS_VERSION="))[13:] + "-linux-amd64"
        served = self.box / "served"
        self.executable(served / name / "nats-server", "fetched nats")
        subprocess.run(["tar", "-czf", f"{name}.tar.gz", name], cwd=served, check=True)
        sums = f"{self.digest(served / f'{name}.tar.gz')}  {name}.tar.gz\n"
        self.executable(self.box / "bin/curl", '#!/bin/sh\necho x >>"$BOX/fetched"\ncp "$BOX/served/${2##*/}" .\n')
        self.converted()
        cached = self.rt / "cache/nats-server"
        cached.rename(self.rt / "cache/nats-server-v1.0.0")
        self.record(self.NOW, self.NOW)
        self.executable(self.box / "release/orbit-hub", "next")
        self.executable(self.box / "release/orbit-agent", "next")
        proved = {"runtime_id": self.NOW, "agent_id": self.NOW}

        (served / "SHA256SUMS").write_text(sums.replace(sums[:8], "00000000"))
        self.refresh("reserve", *NODES, code=1)
        self.assertFalse(cached.exists())
        (served / "SHA256SUMS").write_text(sums)
        # The outer agent parses all of stdout. Its first publish then goes through.
        self.assertEqual(json.loads(self.refresh("reserve", *NODES)), proved)
        self.assertEqual(cached.read_text(), "fetched nats")
        fetched = (self.box / "fetched").read_text()
        self.assertEqual(json.loads(self.refresh("reserve", *NODES)), proved)
        self.assertEqual((self.box / "fetched").read_text(), fetched, "the second one finds it cached")
        cached.unlink()
        rt, ag = self.outer_publish("next", "next")
        self.assertEqual(json.loads((self.box / "pending").read_text())["proved"], proved)
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({self.NOW, rt}, {self.NOW, ag}))
        self.assertEqual((self.rt / rt / "bin/nats-server").read_text(), "fetched nats")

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
        self.assertEqual(self.prove(), "")
        self.assert_shared(ag)
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))

    def test_a_hub_only_publish_moves_an_unchanged_nats_server(self):
        self.converted()
        agent = (self.ag / self.NOW / "bin/orbit-agent").read_text()
        rt, ag = self.publish(hub="next hub", agent=agent)
        for unit in ("nats-server", "orbit-hub"):
            self.assertEqual(self.runs(HUB, unit), f"srv/orbit-runtime/{rt}/bin/{unit}")
        self.assertEqual(self.prove(), "")
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))

    def test_a_third_build_is_refused_while_the_predecessor_is_in_use(self):
        self.converted()
        _, second = self.publish(agent="second")
        child = self.drain(self.NOW)
        self.assertEqual(self.prove(), f"deferred {self.ag}/{self.NOW}\n")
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

    def interrupted(self, publish, stage):
        """The proved build NOW beside a publish `b` that was cut off at a stage before its proof."""
        self.converted()
        rt, ag = publish("b", "b")
        if stage != "publish":
            self.refresh("agents")
        if stage == "converge":
            self.fleet("converge")
        self.log()
        return rt, ag

    def standalone(self, hub, agent, code=0):
        return self.publish(hub, agent, code)

    def recorded(self, hub, agent, code=0):
        # Every publish of the outer orbit-agent before a proof finds the record of the last one.
        self.record(self.NOW, self.NOW)
        return self.outer_publish(hub, agent, code)

    def older(self, hub, agent, code=0):
        self.record(self.NOW, self.NOW)
        return self.outer_publish(hub, agent, code, older=True)

    def proved_pair(self):
        """A proved pair whose ids are the ones a publish of the same files gets."""
        self.converted()
        pair = self.publish("hub a", "agent a")
        self.assertEqual(self.prove(), "")
        self.log()
        return pair

    def test_the_proved_build_outlives_every_publish_until_a_proof(self):
        # Each publish is interrupted before its proof. Some leave one of the two files as it was proved, so `current` of
        # that folder is the proved build and the other one is not.
        reverts = ([("b", "b"), ("c", "a"), ("d", "d")], [("b", "b"), ("a", "c"), ("d", "d")],
                   [("b", "a"), ("b", "c"), ("d", "c"), ("d", "d")])
        # A record names the proved build itself, so one order is enough there.
        # "unrecorded" is an outer agent before its first proof, such as of a staged default.
        for name, pairs in [*((n, p) for n in ("standalone", "unrecorded") for p in reverts),
                            *((n, reverts[0]) for n in ("recorded", "older"))]:
            with self.subTest(publisher=name, pairs=pairs), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                rt, ag = self.proved_pair()
                if name in ("recorded", "older"):
                    self.record(rt, ag)
                for hub, agent in pairs:
                    if name == "standalone":
                        self.publish(f"hub {hub}", f"agent {agent}")
                    else:
                        self.outer_publish(f"hub {hub}", f"agent {agent}", older=name == "older")
                    self.assertIn(rt, self.held(self.rt))
                    self.assertIn(ag, self.held(self.ag))
                    self.assertLessEqual(max(len(self.held(self.rt)), len(self.held(self.ag))), 2)
                    self.refresh("agents")
                    self.fleet("converge")
                self.assertFalse([l for l in self.log() if "proxy" in l])

    def test_a_publish_after_an_unproved_one_keeps_the_proved_build(self):
        for name in ("standalone", "recorded", "older"):
            for stage in ("publish", "agents", "converge"):
                with self.subTest(publisher=name, stage=stage), tempfile.TemporaryDirectory() as box:
                    self.make(Path(box))
                    publish = getattr(self, name)
                    self.interrupted(publish, stage)
                    rt, ag = publish("c", "c")
                    self.assertEqual((self.held(self.rt), self.held(self.ag)), ({self.NOW, rt}, {self.NOW, ag}))
                    log = self.log()
                    # No proxy is ever stopped to make room: only the role converge moves the ones on the unproved build.
                    self.assertFalse([l for l in log if "proxy" in l])
                    self.assertEqual("fleet converge" in log, stage == "converge")
                    for node in NODES:
                        self.assertEqual(self.runs(node, "orbit-proxy"), f"srv/orbit-agent/{self.NOW}/bin/orbit-agent")
                    if name == "standalone":
                        self.assertEqual(self.prove(), "")
                        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))

    def test_a_recovery_that_fails_refuses_the_publish_and_keeps_both_builds(self):
        for name in ("standalone", "recorded"):
            with self.subTest(name), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                publish = getattr(self, name)
                rt, ag = self.interrupted(publish, "converge")
                pending = (self.box / "pending").read_text()
                (self.box / "fleet-fails").touch()
                for _ in range(2):
                    self.assertIn("did not converge on its proved agent", publish("c", "c", code=1))
                    self.assertEqual((self.held(self.rt), self.held(self.ag)), ({self.NOW, rt}, {self.NOW, ag}))
                    self.assertEqual(os.readlink(self.ag / "current"), self.NOW)
                    self.assertEqual((self.box / "pending").read_text(), pending)
                self.assertFalse([l for l in self.log() if "proxy" in l])
                (self.box / "fleet-fails").unlink()
                _, third = publish("c", "c")
                self.assertEqual(self.held(self.ag), {self.NOW, third})

    def test_a_recovery_waits_for_the_connections_of_the_unproved_proxies(self):
        _, ag = self.interrupted(self.standalone, "converge")
        (self.box / "drains").touch()
        self.assertIn("no third build", self.publish("c", "c", code=1))
        self.assertEqual(self.held(self.ag), {self.NOW, ag})
        self.assertFalse([l for l in self.log() if "proxy" in l])
        for child in (self.box / "proc").glob("8*"):
            self.end(child)
        _, third = self.publish("c", "c")
        self.assertEqual(self.held(self.ag), {self.NOW, third})

    # ---- the message bus

    TEMPLATE = (HERE / "../../crates/agent/assets/systemd/orbit-bus.service").read_text()

    def stage_bus(self, name, unit=TEMPLATE):
        self.executable(self.box / "release/orbit-hub", BUS_HUB.replace("{name}", name))
        self.executable(self.box / "release/orbit-agent", f"agent {name}")
        self.executable(self.box / "release/orbit-bus", f"bus {name}")
        (self.box / "release/orbit-bus.service").write_text(unit)

    def with_bus(self, name="a"):
        """A proved fleet on the build `name`, which has the message bus."""
        self.converted()
        self.stage_bus(name)
        self.refresh(HEAD=name)
        self.assertEqual(self.prove(), "")
        self.log()
        return os.readlink(self.rt / "current"), os.readlink(self.ag / "current")

    def assert_bus(self, build):
        for unit in ("nats-server", "orbit-hub", "orbit-bus"):
            self.assertEqual(self.runs(HUB, unit), f"srv/orbit-runtime/{build}/bin/{unit}")
        unit = (self.box / "orbit-bus.service").read_text()
        self.assertNotIn("{{", unit)
        for line in (f"ExecStart={self.box}/{HUB}/opt/orbit-runtime/current/bin/orbit-bus",
                     f"Environment=ORBIT_BUS_CONFIG={self.box}/run/orbit-bus/bus.json", "RuntimeDirectory=orbit-bus"):
            self.assertIn(line, unit.splitlines())
        # The key is in one private file in memory, and in nothing that a copy of the guest or a record would hold.
        config = self.box / "run/orbit-bus/bus.json"
        self.assertEqual((config.read_text(), config.stat().st_mode & 0o777), (SECRET + "\n", 0o600))
        self.assertEqual([p.name for p in config.parent.iterdir()], ["bus.json"])
        self.assertFalse((self.box / "before").exists() or (self.box / "before.new").exists() or (self.box / "candidate").exists())
        for path in (self.box / "pending", self.box / "orbit-bus.service", self.rt / build / "units/bus-config"):
            self.assertNotIn(SECRET, path.read_text() if path.exists() else "")

    def state(self):
        """All that a failed publish must leave as it was."""
        read = lambda path: path.read_text() if path.exists() else None
        return {
            "current": [os.readlink(root / "current") for root in (self.rt, self.ag)],
            "builds": [self.held(root) for root in (self.rt, self.ag)],
            "version": [read(root / "current/VERSION") for root in (self.rt, self.ag)],
            "runs": {(g, u.name): self.runs(g, u.name.removesuffix(".service"))
                     for g in (HUB, *NODES) for u in (self.box / g / "pids").iterdir()},
            "files": {name: read(self.box / name) for name in ("orbit-bus.service", "record", "pending", "candidate", "state/hub.db",
                                                                "nats/nats-auth.conf", "nats/ws.pem", "before/hub.db")},
        }

    def test_a_refresh_starts_the_bus_beside_nats_once_the_database_is_migrated(self):
        self.converted()
        self.stage_bus("a")
        self.refresh()
        rt, ag = (os.readlink(root / "current") for root in (self.rt, self.ag))
        self.assert_bus(rt)
        log = [l for l in self.log() if l.startswith(HUB)]
        # NATS and the Hub come first: bus-config needs the schema that this Hub migrates.
        self.assertEqual(log, [f"{HUB} {l}" for l in ("stop orbit-hub.service", "restart nats-server", "restart orbit-hub",
                                                       "restart orbit-bus.service")])
        pending = json.loads((self.box / "pending").read_text())
        self.assertEqual((pending["bus_sha256"], pending["bus_unit_sha256"]),
                         (self.digest(self.box / "release/orbit-bus"), self.digest(self.box / "release/orbit-bus.service")))
        self.assertEqual(self.prove(), "")
        self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))
        self.assert_bus(rt)
        # The next build moves all three.
        self.stage_bus("b")
        self.refresh()
        self.assert_bus(os.readlink(self.rt / "current"))
        self.assertEqual(self.prove(), "")
        self.assertEqual(len(self.held(self.rt)), 1)

    def test_the_unit_and_the_bus_are_part_of_the_build(self):
        rt, _ = self.with_bus()
        for change in (lambda: (self.box / "release/orbit-bus.service").write_text(self.TEMPLATE + "# next\n"),
                       lambda: self.executable(self.box / "release/orbit-bus", "next bus")):
            change()
            self.refresh(HEAD="a")
            now = os.readlink(self.rt / "current")
            self.assertNotEqual(now, rt)
            self.assert_bus(now)
            rt = now
            self.assertEqual(self.refresh("resume", HEAD="a"), "")
        self.assertIn("# next\n", (self.box / "orbit-bus.service").read_text())
        (self.box / "release/orbit-bus").unlink()
        self.refresh("resume", HEAD="a", code=3)

    # Apart from each other, so that they run side by side.
    def test_a_bus_that_does_not_start_brings_the_former_runtime_on_nats_back(self):
        self.failure("nats", "bus-fails", "orbit-bus does not start")

    def test_a_bus_that_does_not_start_brings_the_former_bus_back(self):
        self.failure("bus", "bus-fails", "orbit-bus does not start")

    def test_an_unusable_bus_brings_the_former_runtime_on_nats_back(self):
        self.failure("nats", "no-bus", "has no usable message bus")

    def test_an_unusable_bus_brings_the_former_bus_back(self):
        self.failure("bus", "no-bus", "has no usable message bus")

    def test_a_refused_bus_config_brings_the_former_runtime_on_nats_back(self):
        self.failure("nats", "no-config", "orbit-bus does not start")

    def test_a_refused_bus_config_brings_the_former_bus_back(self):
        self.failure("bus", "no-config", "orbit-bus does not start")

    def test_a_hub_without_its_database_brings_the_former_runtime_on_nats_back(self):
        self.failure("nats", "no-database", "does not answer with its database up")

    def test_a_hub_without_its_database_brings_the_former_bus_back(self):
        self.failure("bus", "no-database", "does not answer with its database up")

    def failure(self, before, marker, words):
        rt, ag = self.with_bus() if before == "bus" else self.proved_pair()
        self.record(rt, ag)
        state = self.state()
        self.stage_bus("b")
        for split in (False, True):
            with self.subTest(split=split):
                (self.box / marker).write_text("b")
                if split:
                    self.refresh("candidate", *NODES)
                    self.assertTrue((self.box / "candidate").exists())
                    # The Hub is a candidate only: nothing proves or collects it.
                    self.assertIn("the current build is not proved", self.refresh("collect", code=1))
                    error = self.refresh("commit", *NODES, code=1)
                else:
                    error = self.refresh(code=1)
                self.assertIn(words, error)
                self.assertIn("the runtime from before this publish is back", error)
                self.assertEqual(self.state(), state)
                (self.box / marker).unlink()
        # The next try goes through.
        self.refresh()
        self.assert_bus(os.readlink(self.rt / "current"))

    def test_a_broker_config_that_fails_brings_the_former_runtime_back(self):
        rt, ag = self.with_bus()
        self.record(rt, ag)
        state = self.state()
        self.stage_bus("b")
        (self.box / "release/orbit-hub").write_text(BUS_HUB.replace("{name}", "b nats-config bus-config").replace('[ "$1" = bus-config ] || exit 0', 'exit 1'))
        conf = self.box / "nats/nats.conf"
        conf.write_text("include nats-auth.conf\n")
        script = (self.box / "refresh").read_text()
        (self.box / "refresh").write_text(script.replace("\nNATS_CONF=/etc/nats/nats.conf\n", f"\nNATS_CONF={conf}\n"))
        self.assertIn("failed to render NATS broker config", self.refresh(code=1))
        self.assertEqual(self.state(), state)

    def test_a_candidate_waits_for_its_caller_and_can_be_taken_back(self):
        rt, ag = self.proved_pair()
        self.record(rt, ag)
        state = self.state()
        self.stage_bus("a")
        self.refresh("candidate", *NODES)
        self.assertFalse((self.box / "orbit-bus.service").exists())
        self.assertNotEqual(self.state(), state)
        self.assertTrue((self.box / "before/hub.db").exists())
        self.assertIn("the current build is not proved", self.refresh("collect", code=1))
        (self.box / "record").rename(self.box / "no-record")
        self.assertIn("the last publish is not finished", self.refresh("collect", code=1))
        (self.box / "no-record").rename(self.box / "record")
        self.assertEqual((self.box / "before").stat().st_mode & 0o777, 0o700)
        self.refresh("rollback", *NODES)
        self.assertEqual(self.state(), state)
        self.assertEqual(self.refresh("rollback") + self.refresh("commit"), "")
        self.assertEqual(self.state(), state)

    def test_a_publish_with_the_bus_cut_off_before_any_step_finishes_on_the_retry(self):
        self.cut_bus("before")

    def test_a_publish_with_the_bus_cut_off_after_any_step_finishes_on_the_retry(self):
        self.cut_bus("after")

    def cut_bus(self, when):
        step = 0
        while True:
            step += 1
            with self.subTest(when=when, step=step), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                self.record(self.NOW, self.NOW)
                self.stage_bus("a")
                self.refresh(code=None, CUT=f"{when}{step}")
                done = len((self.box / "calls").read_text().splitlines()) < step
                self.assertIn(self.NOW, self.held(self.rt))
                # Either the next step of the fleet finishes it, or another publish does.
                if step % 2 and (self.box / "candidate").exists():
                    self.refresh("agents", code=None)
                self.refresh()
                self.assert_bus(os.readlink(self.rt / "current"))
                self.assertEqual(self.told(), self.ORIGIN)
                self.assertIn(self.NOW, self.held(self.rt))
            if done:
                break
        self.assertGreater(step, 8)

    def test_a_first_publish_that_fails_leaves_no_runtime(self):
        subprocess.run([self.box / "bin/systemctl", "stop", "nats-server", "orbit-hub"], env=self.env(GUEST=HUB), check=True)
        for root in (self.rt, self.ag):
            (root / "current").unlink()
            for name in (self.OLD, self.NOW):
                shutil.rmtree(root / name)
        (self.box / "state/hub.db").unlink()
        self.stage_bus("a")
        (self.box / "bus-fails").write_text("a")
        self.assertIn("orbit-bus does not start", self.refresh(code=1))
        self.assertEqual((self.held(self.rt), self.held(self.ag)), (set(), set()))
        for path in (self.rt / "current", self.ag / "current", self.box / "state/hub.db", self.box / "orbit-bus.service", self.box / "pending"):
            self.assertFalse(os.path.lexists(path), path)
        (self.box / "bus-fails").unlink()
        (self.box / "state/hub.db").touch()
        self.refresh()
        self.assert_bus(os.readlink(self.rt / "current"))

    def test_a_hub_without_the_bus_stays_on_nats(self):
        self.converted()
        # Files that an earlier build left are no part of it.
        self.stage_bus("a")
        rt, _ = self.publish("hub", "agent")
        self.assertFalse((self.rt / rt / "bin/orbit-bus").exists() or (self.box / "orbit-bus.service").exists())
        self.assertFalse((self.box / "candidate").exists())
        self.assertEqual({p.name for p in (self.box / HUB / "pids").iterdir()}, {"nats-server.service", "orbit-hub.service"})
        self.assertNotIn("bus_sha256", json.loads((self.box / "pending").read_text()))
        self.assertEqual(self.prove(), "")

    def test_a_hub_without_the_bus_after_one_that_has_it_takes_the_bus_away(self):
        self.with_bus()
        self.executable(self.box / "release/orbit-hub", "hub")
        for mode in ((), ("candidate",)):
            self.refresh(*mode)
            rt = os.readlink(self.rt / "current")
            self.assertFalse((self.box / "orbit-bus.service").exists() or (self.box / HUB / "pids/orbit-bus.service").exists())
            self.assertEqual(self.runs(HUB, "orbit-hub"), f"srv/orbit-runtime/{rt}/bin/orbit-hub")
        self.assertEqual(self.prove(), "")

    # A Hub without the bus after one that has it. Whatever fails on the way, the bus fleet is back as it was.
    def test_a_downgrade_whose_hub_does_not_start_brings_the_bus_back(self):
        self.failed_downgrade("orbit-hub.service")

    def test_a_downgrade_whose_nats_does_not_start_brings_the_bus_back(self):
        self.failed_downgrade("nats-server.service")

    def test_a_downgrade_without_its_database_or_nats_brings_the_bus_back(self):
        for marker, words in (("no-database", "does not answer with its database up"), ("no-nats", "is not connected to NATS")):
            self.failed_downgrade(marker, words) if marker == "no-database" else self.failed_downgrade(marker, words, prepared=True)

    def failed_downgrade(self, failure, words="", prepared=False):
        if not prepared:
            rt, ag = self.with_bus()
            self.record(rt, ag)
        state = self.state()
        rt = state["current"][0]
        self.executable(self.box / "release/orbit-hub", "hub without it")
        self.executable(self.box / "release/orbit-agent", "agent without it")
        unit = failure.endswith(".service")
        for split in (False, True):
            with self.subTest(failure=failure, split=split):
                marker = self.box / ("only" if unit else failure)
                marker.write_text(f"{failure} {rt}\n" if unit else "")
                if split and not unit:
                    self.refresh("candidate", *NODES)
                    error = self.refresh("commit", *NODES, code=1)
                else:
                    error = self.refresh(*(("candidate", *NODES) if split else ()), code=1)
                self.assertIn(words, error)
                self.assertEqual(self.state(), state)
                self.assert_bus(rt)
                marker.unlink()

    def test_a_downgrade_cut_off_at_any_step_finishes_on_the_retry(self):
        step = 0
        while True:
            step += 1
            with self.subTest(step=step), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                rt, ag = self.with_bus()
                self.record(rt, ag)
                self.executable(self.box / "release/orbit-hub", "hub without it")
                self.refresh(code=None, CUT=f"after{step}")
                done = len((self.box / "calls").read_text().splitlines()) < step
                self.assertIn(rt, self.held(self.rt))
                self.refresh()
                now = os.readlink(self.rt / "current")
                for unit in ("nats-server", "orbit-hub"):
                    self.assertEqual(self.runs(HUB, unit), f"srv/orbit-runtime/{now}/bin/{unit}")
                self.assertFalse((self.box / "orbit-bus.service").exists() or (self.box / "candidate").exists()
                                 or (self.box / "before").exists() or (self.box / HUB / "pids/orbit-bus.service").exists())
            if done:
                break
        self.assertGreater(step, 8)

    def test_an_unproved_bus_gives_way_to_the_proved_runtime_on_nats(self):
        rt, ag = self.proved_pair()
        self.stage_bus("a")
        self.refresh()
        self.refresh("agents")
        self.fleet("converge")
        # Committed, but the fleet was never proved with it. The next publish takes it back first.
        self.stage_bus("b")
        self.refresh("reserve", *NODES)
        self.assertEqual(self.runs(HUB, "orbit-hub"), f"srv/orbit-runtime/{rt}/bin/orbit-hub")
        self.assertFalse((self.box / "orbit-bus.service").exists())
        self.refresh()
        self.assert_bus(os.readlink(self.rt / "current"))
        self.assertIn(rt, self.held(self.rt))

    def test_a_bus_hub_without_its_bus_is_refused_before_anything_moves(self):
        rt, ag = self.proved_pair()
        state = self.state()
        for missing in ("orbit-bus", "orbit-bus.service"):
            self.stage_bus("a")
            (self.box / "release" / missing).unlink()
            self.assertIn(f"has no {missing}\n", self.refresh(code=1))
            self.assertEqual((self.state(), self.log()), (state, []))

    def test_a_stale_bus_moves_with_the_agents_and_holds_the_collection_back(self):
        rt, _ = self.with_bus()
        exe = self.exe(HUB, "orbit-bus")
        old = self.rt / self.OLD / "bin/orbit-bus"
        self.executable(old, "old bus")
        for link in (exe, self.box / HUB / "proc" / exe.parent.name / "exe"):
            link.unlink()
            link.symlink_to(old)
        self.assertIn("orbit-bus does not run the current build", self.refresh("collect", code=1))
        self.assertEqual(self.refresh("agents"), "moved orbit-bus\n")
        self.assert_bus(rt)
        self.assertEqual(self.refresh("collect"), "")

    # ---- a clone's `runtime`

    def test_a_clones_retry_builds_the_bus_that_an_earlier_record_does_not_name(self):
        # The tooling before the bus recorded two digests of a Hub that has `bus-config`, and was cut off.
        self.converted()
        self.stage_bus("next")
        for file in ("orbit-bus", "orbit-bus.service"):
            (self.box / "release" / file).unlink()
        sha = lambda file: self.digest(self.box / "release" / file)
        record = {"commit": "head", HUB_SHA: sha("orbit-hub"), "agent_sha256": sha("orbit-agent"),
                  "proved": {"runtime_id": self.NOW, "agent_id": self.NOW}}
        (self.box / "pending").write_text(json.dumps(record))
        # VERSION names HEAD, so only that record asks for a build.
        (self.rt / "current/VERSION").write_text("commit=head\n")
        self.refresh("resume", HEAD="head", code=3)
        out = self.clone_runtime(BUILD="1")
        self.assertIn("the last publish was not finished", out)
        self.assertIn("BUILD -p orbit-hub -p orbit-agent -p orbit-bus", out)
        self.assert_bus(os.readlink(self.rt / "current"))
        self.assertFalse((self.box / "pending").exists())
        self.assertIn("fits HEAD; no build", self.clone_runtime())

    def test_a_clones_retry_of_a_hub_without_the_bus_needs_no_build(self):
        self.converted()
        self.executable(self.box / "release/orbit-hub", "next")
        self.executable(self.box / "release/orbit-agent", "next")
        sha = lambda file: self.digest(self.box / "release" / file)
        (self.box / "pending").write_text(json.dumps({"commit": "head", HUB_SHA: sha("orbit-hub"), "agent_sha256": sha("orbit-agent"),
                                                      "proved": {"runtime_id": self.NOW, "agent_id": self.NOW}}))
        self.assertEqual(self.refresh("resume", HEAD="head"), "")
        out = self.clone_runtime()
        self.assertIn("finishing the publish", out)
        self.assertNotIn("BUILD", out)
        self.assertFalse((self.box / "orbit-bus.service").exists())

    def clone_runtime(self, code=0, **env):
        """orbit-clone.sh runtime, with the container's commands run here and a build that fails when it is asked for."""
        script = r"""
. "$1/fanout-common.sh"
eval "$(sed -n '/^cmd_runtime() {$/,/^}$/p' "$1/orbit-clone.sh")"
for fn in running_clone guard_or_refuse wait_fleet hub_ca_trust hub_env_ensure hub_proxy_ensure hub_db_ready nats_auth_ensure tooling_push; do
  eval "$fn() { :; }"
done
RUNTIME_DIR=$BOX/srv/orbit-runtime
# BUILD=1 makes what the build of a checkout with the bus leaves in target/release.
rust_toolchain_ensure() { if [ -z "${BUILD:-}" ]; then echo BUILD; exit 9; fi; }
mkdir -p "$BOX/fanout"; echo 'mig_slot_acquire_guarded() { :; }; mig_slot_release() { :; }' >"$BOX/fanout/fanout-slots.sh"; FANOUT_HERE=$BOX/fanout
runtime_commit() { sed -n 's/^commit=//p' "$BOX/srv/orbit-runtime/current/VERSION"; }
runtime_id() { readlink "$BOX/srv/orbit-runtime/current"; }
as_agent() {
  shift 2
  case "$*" in
    "git rev-parse HEAD") echo "$HEAD" ;;
    "test -f "*) [ -n "${BUILD:-}" ] ;;
    *"dev/cargo.sh build"*) all="$*"; echo "BUILD${all##*--release}"; echo "bus next" >"$BOX/release/orbit-bus" ;;
    "install -m 0644 "*) cp "$REPO/$4" "$BOX/release/" ;;
    *) return 1 ;;
  esac
}
cx() {
  shift
  case "$1" in
    "$RUNTIME_REFRESH") shift; bash "$BOX/refresh" "$@" ;;
    sh) "$@" ;;
    "$FLEET_TOOL") if [ "$2" = agents ]; then bash "$BOX/refresh" agents; else "$BOX/bin/fleet" "$2"; fi ;;
    *) echo "unexpected $*"; return 1 ;;
  esac
}
cmd_runtime c
"""
        done = subprocess.run(["bash", "-euc", script, "t", HERE], capture_output=True, text=True,
                              env=self.env(FANOUT_HOST="beast", PROG="t", NO_BUILD="0", DRY_RUN="0", HEAD="head",
                                           REPO=str(HERE / "../.."), **env))
        self.assertEqual(done.returncode, code, done.stdout + done.stderr)
        return done.stdout + done.stderr

    def test_a_clones_runtime_finishes_a_publish_cut_off_at_any_point(self):
        # Between the two folders (VERSION names HEAD already), before the second link, and before the Hub restarts.
        for cut in ({"CUT_CHOWN": "1"}, {"CUT_CHOWN": "2"}, {"CUT": "restarts"}):
            for hub, agent in (("next", "next"), (f"hub {self.NOW}", "next"), ("next", f"agent {self.NOW}")):
                with self.subTest(cut=cut, hub=hub, agent=agent), tempfile.TemporaryDirectory() as box:
                    self.make(Path(box))
                    self.converted()
                    self.executable(self.box / "release/orbit-hub", hub)
                    self.executable(self.box / "release/orbit-agent", agent)
                    if "CUT" in cut:
                        # The last call of a whole publish is the one that restarts the Hub's units.
                        self.refresh("reserve", HEAD="head")
                        cut = {"CUT": f"before{len((self.box / 'calls').read_text().splitlines()) + 1}"}
                    self.refresh(code=None, HEAD="head", **cut)
                    self.assertTrue((self.box / "pending").exists())
                    out = self.clone_runtime()
                    self.assertIn("finishing the publish", out)
                    self.assertNotIn("BUILD", out)
                    rt, ag = (os.readlink(root / "current") for root in (self.rt, self.ag))
                    self.assertEqual((self.rt / rt / "bin/orbit-hub").read_text(), hub)
                    self.assert_shared(ag)
                    self.assertEqual((self.ag / ag / "bin/orbit-agent").read_text(), agent)
                    for unit in ("nats-server", "orbit-hub"):
                        self.assertEqual(self.runs(HUB, unit), f"srv/orbit-runtime/{rt}/bin/{unit}")
                    self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))
                    self.assertFalse((self.box / "pending").exists())
                    # Proved: the next one keeps the runtime and restarts nothing.
                    self.log()
                    self.assertIn("fits HEAD; no build", self.clone_runtime())
                    self.assertEqual(self.log(), ["fleet converge"])

    def test_a_healthy_previous_pair_does_not_prove_a_publish_that_was_cut_off(self):
        # One file changed, and the publish stopped before its link: VERSION names HEAD and everything runs the old pair.
        for hub, agent, cut in (("hub a", "next", "2"), ("next", "agent a", "1"), ("next", "next", "1")):
            with self.subTest(hub=hub, agent=agent), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                rt, ag = self.proved_pair()
                self.executable(self.box / "release/orbit-hub", hub)
                self.executable(self.box / "release/orbit-agent", agent)
                (self.box / "chowns").unlink()
                self.refresh(code=None, HEAD="head", CUT_CHOWN=cut)
                self.assertEqual((os.readlink(self.rt / "current"), os.readlink(self.ag / "current")), (rt, ag))
                pending, held = (self.box / "pending").read_text(), (self.held(self.rt), self.held(self.ag))
                self.fleet("converge")
                for _ in range(2):
                    self.assertIn("the last publish is not finished", self.refresh("collect", code=1))
                    self.assertEqual((self.box / "pending").read_text(), pending)
                    self.assertEqual((self.held(self.rt), self.held(self.ag)), held)
                out = self.clone_runtime()
                self.assertIn("finishing the publish", out)
                self.assertNotIn("BUILD", out)
                rt, ag = (os.readlink(root / "current") for root in (self.rt, self.ag))
                self.assertEqual((self.rt / rt / "bin/orbit-hub").read_text(), hub)
                self.assertEqual((self.ag / ag / "bin/orbit-agent").read_text(), agent)
                self.assert_shared(ag)
                self.assertFalse((self.box / "pending").exists())
                self.assertEqual((self.held(self.rt), self.held(self.ag)), ({rt}, {ag}))

    def test_a_clones_runtime_builds_when_the_cut_off_publish_lost_its_binaries(self):
        self.converted()
        self.publish("next", "next")
        (self.box / "release/orbit-agent").unlink()
        out = self.clone_runtime(code=9)
        self.assertIn("building the runtime (the last publish was not finished", out)

    # ---- the Hub's HTTP origin

    ORIGIN = "http://10.232.2.11:8080"

    def seeded_env(self):
        """The hub.env that inner-setup.sh gave a fleet before its Hub told nodes an origin, with the secrets added later."""
        setup = (HERE / "inner-setup.sh").read_text()
        seeded = setup.split("cat > /etc/orbit/hub.env <<'ENV'\n")[1].split("\nENV\n")[0]
        lines = [line for line in seeded.splitlines() if not line.startswith("ORBIT_HUB_URL=")]
        self.assertIn("ORBIT_LISTEN=0.0.0.0:8080", lines)
        return "\n".join([*lines, f"ORBIT_NATS_SEED={SECRET}"]) + "\n"

    def hub_env(self, text):
        """The fleet's hub.env is `text`, and its Hub runs with it."""
        (self.box / "hub.env").write_text(text)
        (self.box / "hub.env").chmod(0o600)
        self.start(HUB, "orbit-hub")
        self.log()

    def told(self):
        """The origin the running Hub tells a node."""
        done = subprocess.run([self.box / "bin/curl", "http://hub/api/v1/nodes/whoami"], env=self.env(GUEST=HUB),
                              capture_output=True, text=True, check=True)
        return json.loads(done.stdout)["data"].get("hub_url")

    def test_a_deploy_gives_a_fleet_seeded_without_the_origin_its_own(self):
        # Only what the outer orbit-agent runs: the reservation and the publish, no fanout-common.sh.
        for bus in (False, True):
            with self.subTest(bus=bus), tempfile.TemporaryDirectory() as box:
                self.make(Path(box))
                self.converted()
                hub = BUS_HUB.replace("{name}", "new") if bus else "hub new"
                if bus:
                    self.stage_bus("new")
                before = self.seeded_env()
                self.hub_env(before)
                self.assertIsNone(self.told())
                self.outer_publish(hub, "agent new")
                self.assertEqual(self.told(), self.ORIGIN)
                self.assertEqual((self.box / "hub.env").read_text(), before + f"ORBIT_HUB_URL={self.ORIGIN}\n")
                self.assertEqual((self.box / "hub.env").stat().st_mode & 0o777, 0o600)
                self.assertEqual([p.name for p in self.box.glob("hub.env*")], ["hub.env"])
                self.assertIn(f"{HUB} restart orbit-hub", self.log())
                self.prove()

    def test_the_origin_reaches_a_hub_whose_build_did_not_change(self):
        # Also where an earlier publish wrote the setting and was cut off before the Hub restarted with it.
        self.publish("hub same", "agent")
        for written in ("", f"ORBIT_HUB_URL={self.ORIGIN}\n"):
            with self.subTest(written=written):
                self.hub_env(self.seeded_env())
                (self.box / "hub.env").write_text(self.seeded_env() + written)
                (self.box / "pending").unlink(missing_ok=True)
                self.publish("hub same", "agent")
                self.assertEqual(self.told(), self.ORIGIN)
                self.assertEqual(self.log(), [f"{HUB} restart orbit-hub"])
                (self.box / "pending").unlink()
                self.publish("hub same", "agent")
                self.assertEqual(self.log(), [], "a Hub that has the origin stays up")

    def test_an_origin_that_is_set_stays_and_an_empty_one_does_not(self):
        own = "ORBIT_HUB_URL=https://hub.example.com:8443"
        for text, origin in ((f"{own}\nORBIT_NATS_SEED={SECRET}\n", own.split("=")[1]),
                             (f"ORBIT_HUB_URL=\nORBIT_NATS_SEED={SECRET}\n", self.ORIGIN),
                             # A last line without its end stays a line of its own.
                             (f"ORBIT_NATS_SEED={SECRET}", self.ORIGIN)):
            with self.subTest(origin=origin, text=text.count("\n")):
                self.hub_env(text)
                (self.box / "pending").unlink(missing_ok=True)
                self.publish("hub set", "agent")
                self.assertEqual(self.told(), origin)
                self.assertIn(f"ORBIT_NATS_SEED={SECRET}", (self.box / "hub.env").read_text().splitlines())

    def test_every_way_to_set_a_fleet_up_names_the_same_origin(self):
        common = subprocess.run(["bash", "-c", '. "$1/fanout-common.sh"; printf %s "$INNER_HUB_URL"', "t", str(HERE)],
                                env={**os.environ, "FANOUT_HOST": "beast", "PROG": "t"}, capture_output=True, text=True, check=True)
        self.assertEqual(common.stdout, self.ORIGIN)
        self.assertIn(f"\nORBIT_HUB_URL={self.ORIGIN}\n", (HERE / "inner-setup.sh").read_text())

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
