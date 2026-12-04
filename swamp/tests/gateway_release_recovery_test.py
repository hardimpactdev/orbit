"""Run the real Gateway cutover and console recovery scripts against isolated services."""
import fcntl
import hashlib
import json
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OPERATION = "42"
HORIZON = "orbit-gateway-horizon.service"
MANAGED_HORIZON = "orbit-process-71-horizon.service"
WORKFLOW = "swamp/workflows/workflow-production-release-activate.yaml"
CONTROLLER = "swamp/scripts/gateway-release-container.sh"
EARLIER = "e" * 40
# Only the release-container operations that change power state matter to the handover.
# Only the release-container operations that change containers matter to the handover. Each records the count.
CTL = """import os, sys
from pathlib import Path
state = Path(os.environ["FIXTURE_ROOT"]) / "state"
action = sys.argv[1]
keys = {os.environ["FIXTURE_SHA"]: "candidate", os.environ["FIXTURE_OLD"]: "former", "e" * 40: "earlier"}
key = {sha[:12]: name for sha, name in keys.items()}.get(sys.argv[3] if len(sys.argv) > 3 else "")
def event(text):
    with (state / "events").open("a") as out:
        print(text, file=out)
        print("count %d" % sum((state / name).exists() for name in ("prep", "candidate", "former", "earlier", "orphan")), file=out)
if action == "address":
    print("10.1.0.2" if key == "candidate" else "10.1.0.3")
elif action in ("retire", "resume") and (state / key).exists():
    (state / key).write_text("Stopped" if action == "retire" else "Running")
    event(("stop " if action == "retire" else "start ") + key)
    if os.environ.get("FIXTURE_INTERRUPT") == "after " + key + (" stop" if action == "retire" else " start"):
        os.killpg(os.getpgrp(), 9)
elif action == "seed":
    if (state / "seed-fails").exists():
        sys.exit("seed failed")
    # Preparation is always a clone of the current live; one cloned from another release is replaced.
    origin = state / "prep-from"
    live = next(sha for sha in keys if sha[:12] == sys.argv[3])
    if (state / "prep").exists() and origin.exists() and origin.read_text() != live:
        (state / "prep").unlink()
        event("delete prep")
    if not (state / "prep").exists():
        (state / "prep").write_text("Stopped")
        origin.write_text(live)
        event("seed prep")
elif action == "demote":
    target = keys[sys.argv[4]]
    if (state / target).exists():
        (state / target).unlink()
        if not (state / "prep").exists():
            (state / "prep").write_text("Stopped")
        event("demote " + target)
elif action == "remove" and (state / key).exists():
    (state / key).unlink()
    event("delete " + key)
elif action == "rest" and (state / "prep").exists():
    (state / "prep").write_text("Stopped")
"""
PROTOCOL = "# orbit-gateway-recovery-protocol: 4\n"


def stub(name, args):
    root = Path(os.environ["FIXTURE_ROOT"])
    action = args[0]
    machine = os.environ.get("FIXTURE_MACHINE", "host")
    state = root / "state"

    def event(value):
        with (state / "events").open("a") as out:
            print(value, file=out)

    def interrupt(at):
        if os.environ.get("FIXTURE_INTERRUPT") == at:
            os.killpg(os.getpgrp(), signal.SIGKILL)

    sha, old = os.environ["FIXTURE_SHA"], os.environ["FIXTURE_OLD"]
    candidate = f"gateway-{sha[:12]}"
    if name == "runuser":
        command = args[3:]
        if command[0] == "php8.5":
            print('{"generations":[]}' if "gateway:release:cleanup" in command else (state / "receipt").read_text())
        else:
            return subprocess.call(command)
    elif name == "pgrep":
        # The schedule:work processes still running on this machine, one "pid command" line each, or none.
        if not any("schedule:work" in arg for arg in args):
            return 1
        if (state / f"broken-pgrep-{machine}").exists():
            return 2
        found = sorted(state.glob(f"{machine}-schedule-work-process*"))
        for process in found:
            print(process.read_text().strip() or "4242 /usr/bin/php8.5 artisan schedule:work")
        return 0 if found else 1
    elif name == "sync":
        event(f"sync quiet={(root / 'var/gateway-release-switch/quiet').exists()}")
    elif name == "orbit-gateway-environment":
        assert action == "refresh"
    elif name == "orbit-gateway-site":
        (state / "site").write_text(action)
        event(f"site {action}")
        interrupt(f"after {action} switch")
    elif name == "curl":
        url = args[-1]
        if url.startswith("https:"):
            selected = (state / "site").read_text()
            host = selected == "host"
            upstream = root / "caddy/orbit-gateway-upstream.caddy"
            version = (root / "home/orbit/REVISION").read_text().strip() if host else (
                old if "10.1.0.3" in upstream.read_text() else sha
            )
            event(f"public {selected} {version}")
            if (host and (state / "broken-public").exists()) or (state / f"broken-public-{selected}-{version}").exists():
                return 22
            if url.endswith("/status"):
                interrupt(f"during {selected} public status")
                if (state / f"wrong-public-{version}").exists():
                    version = old if version == sha else sha
        else:
            version = old if "10.1.0.3" in url else sha
        if url.endswith("/status"):
            print(json.dumps({"data": {"status": "ok", "version": version}}))
    elif name == "systemctl":
        unit = args[-1]
        active = state / f"{machine}-{unit}"
        if action == "list-unit-files":
            # systemd 259 exits 1 when no unit file matches a pattern. Without patterns it lists what is enabled.
            event(f"systemctl list-unit-files {unit}")
            if any(arg.endswith(".service") for arg in args):
                return 1
            print("ssh.service enabled enabled\norbit-gateway-web.service enabled enabled")
            return 0
        if action == "list-units" and "--all" in args:
            # Every service unit the container has, running or not.
            if (state / f"broken-unit-list-{machine}").exists():
                return 1
            prefix = f"{machine}-"
            names = {path.name.removeprefix(prefix).removesuffix(".unit").removesuffix(".execstart")
                     for path in state.glob(f"{prefix}*.service*")}
            for unit_name in sorted(names):
                if unit_name.endswith(".service"):
                    print(f"{unit_name} loaded inactive dead")
        elif action == "list-units" and "--state=active" in args:
            # The running services that execute schedule:work: only those matter here.
            prefix = f"{machine}-"
            for service in sorted(state.glob(f"{prefix}*.service")):
                command = state / f"{service.name}.execstart"
                if "schedule-work" in service.name or (command.exists() and "schedule:work" in command.read_text()):
                    print(f"{service.name.removeprefix(prefix)} loaded active running")
        elif action == "show" and "ExecStart" in args:
            command = state / f"{machine}-{unit}.execstart"
            print(command.read_text() if command.exists() else
                  "{ path=/usr/bin/php8.5 ; argv[]=/usr/bin/php8.5 artisan schedule:work ; }" if "schedule-work" in unit else "")
        elif action == "show" and "User" in args:
            user = state / f"{machine}-{unit}.user"
            print(user.read_text().strip() if user.exists() else "orbit")
        elif action == "show" and "WorkingDirectory" in args:
            directory = state / f"{machine}-{unit}.wd"
            print(directory.read_text().strip() if directory.exists() else root / "home/orbit/apps/gateway")
        elif action == "list-units" and "--state=active,activating,deactivating" in args:
            prefix = f"{machine}-"
            for service in sorted(state.glob(f"{prefix}*horizon.service")):
                print(f"{service.name.removeprefix(prefix)} loaded active running")
        elif action == "show" and "KillMode" in args:
            with (root / "home/.orbit/gateway-release.lock").open() as lock:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    locked = True
                else:
                    locked = False
            journal = root / "var/gateway-release-switch"
            operation = journal / "operation"
            horizons = journal / "horizons"
            event(f"drain {machine} locked={locked} operation={operation.read_text().strip() if operation.exists() else '-'}"
                  f" units={','.join(horizons.read_text().splitlines()) if horizons.exists() else '-'}")
            interrupt(f"before {machine} drain")
            print("KillMode=mixed\nSendSIGKILL=no")
        elif action == "show" and "UnitFileState" in args and "--value" not in args:
            if unit.startswith("orbit-gateway-engine") and (state / f"broken-query-{machine}").exists():
                return 1
            enabled = state / f"{machine}-{unit}.enabled"
            # Only the engine can be missing: a release from before it moved has no engine unit.
            found = not unit.startswith("orbit-gateway-engine") or active.exists() or enabled.exists() or \
                (state / f"{machine}-{unit}.unit").exists()
            # A unit file removed under a running process: systemd no longer finds the unit, the process still runs.
            found = found and not (state / f"fragment-removed-{machine}").exists()
            print(f"LoadState={'loaded' if found else 'not-found'}\nActiveState={'active' if active.exists() else 'inactive'}"
                  f"\nUnitFileState={('enabled' if enabled.exists() else 'disabled') if found else ''}")
        elif action == "show" and "ActiveState" in args:
            interrupt(f"after {machine} drain")
            print("active" if active.exists() else "inactive")
        elif action == "is-active":
            return 0 if active.exists() else 3
        elif action == "cat":
            return 0 if active.exists() or (state / f"{machine}-{unit}.unit").exists() else 1
        elif action == "show" and "LoadState" in args:
            # A unit file systemd cannot use reports its own state: masked, bad-setting.
            if (state / f"broken-loadstate-{machine}").exists():
                return 1
            override = state / f"{machine}-{unit}.loadstate"
            print(override.read_text().strip() if override.exists() else
                  "loaded" if active.exists() or (state / f"{machine}-{unit}.unit").exists() else "not-found")
        elif action == "show" and "NRestarts" in args:
            print("3" if (state / f"crashloop-{machine}").exists() else "0")
        elif action == "show" and "MainPID" in args:
            pid = state / f"{machine}-{unit}.pid"
            if (state / f"crashloop-{machine}").exists():
                # systemd restarts a crashing consumer: every look finds another process.
                print(os.getpid() if active.exists() else "0")
            else:
                print(pid.read_text() if active.exists() and pid.exists() else "0")
        elif action in ("start", "enable") and (action == "start" or "--now" in args):
            if machine == candidate and unit == HORIZON and (state / "broken-horizon").exists():
                return 1
            if machine == candidate and (state / f"broken-start-{unit}").exists():
                return 1
            if unit == "orbit-gateway-engine.service" and machine == candidate and not (state / f"{machine}-{unit}.ready").exists():
                # A notify unit's start fails when the consumer never reports ready.
                return 1
            active.touch()
            if action == "enable":
                (state / f"{machine}-{unit}.enabled").touch()
            event(f"start {machine} {unit}")
        elif action in ("stop", "disable") and (action == "stop" or "--now" in args):
            active.unlink(missing_ok=True)
            command = state / f"{machine}-{unit}.execstart"
            if "schedule-work" in unit or (command.exists() and "schedule:work" in command.read_text()):
                # Its schedule:work process ends with the unit.
                (state / f"{machine}-schedule-work-process").unlink(missing_ok=True)
            if action == "disable":
                (state / f"{machine}-{unit}.enabled").unlink(missing_ok=True)
            event(f"stop {machine} {unit}")
        elif action in ("enable", "disable"):
            enabled = state / f"{machine}-{unit}.enabled"
            enabled.touch() if action == "enable" else enabled.unlink(missing_ok=True)
            event(f"systemctl {action} {unit}")
        else:
            event(f"systemctl {action} {unit}")
    elif name == "incus":
        args = args[3:]
        action = args[0]
        if action == "exec":
            machine = args[1]
            command = args[args.index("--") + 1:]
            env = {**os.environ, "FIXTURE_MACHINE": machine}
            if "sha256sum" in command:
                print(hashlib.sha256((state / "env").read_bytes()).hexdigest(), command[-1])
            elif command[-1].endswith("/.gateway-env-digest"):
                marker = state / (machine + "-digest")
                if "cat" in command:
                    if not marker.exists():
                        return 1
                    print(marker.read_text(), end="")
                elif "rm" in command:
                    marker.unlink(missing_ok=True)
                elif "tee" in command:
                    marker.write_bytes(sys.stdin.buffer.read())
                return 0
            elif "rust-release" in command and command[-1].endswith("/orbit-gateway-rust-start.php"):
                # The release fixture has no enabled Rust family sockets in the guest.
                print("optional")
            elif "config:cache" in command:
                if (state / "broken-config").exists():
                    return 1
                (state / (machine + "-cache")).write_bytes((state / "env").read_bytes())
            elif command[0] == "systemctl" and command[1] == "restart" and command[-1] == "orbit-gateway-web.service":
                cached = state / (machine + "-cache")
                if cached.exists():
                    (state / (machine + "-worker")).write_bytes(cached.read_bytes())
                (state / (machine + "-orbit-gateway-web.service")).touch()
            elif command[0] == "ss":
                if (state / "broken-gate").exists():
                    # The probe fails, and so does the lookup that follows it.
                    (state / "probe-failed").touch()
                    event(f"probe {machine} failed")
                    return 1
                # Closing sockets of a former live that a slow reader still drains, one fewer per probe.
                busy = state / f"busy-{machine}"
                count = int(busy.read_text()) if busy.exists() else 0
                print("LISTEN     0      4096   10.1.0.3:8080   0.0.0.0:*")
                for index in range(count):
                    print(f"FIN-WAIT-1 0      4096   10.1.0.3:8080   10.1.0.1:5{index}")
                event(f"probe {machine} {count}")
                if count:
                    busy.write_text(str(count - 1))
                return 0
            elif command[0] == "/bin/sh" and any("NRestarts" in arg for arg in command) and (state / "broken-probe").exists():
                return 1
            elif command[0] == "runuser" and any(arg.endswith("orbit-gateway-scheduler-claim") for arg in command):
                # The minute claim runs for real against the shared state of the fixture.
                return subprocess.call(command, env=env)
            elif command[0] == "pgrep":
                if (state / f"broken-pgrep-{machine}").exists():
                    return 2
                return 0 if (state / f"{machine}-schedule-work-process").exists() else 1
            elif command[0] == "timeout" and command[2] == "tail":
                # Waiting for a schedule:run that is still going: one that ends within its minute ends here.
                run = state / f"{machine}-orbit-gateway-scheduler.service"
                event(f"wait run {machine} {command[3]}")
                if (state / f"{machine}-orbit-gateway-scheduler.service.ends").exists():
                    run.unlink(missing_ok=True)
                    event(f"run ends {machine}")
                    return 0
                return 124
            elif command[0] in ("systemctl", "/bin/sh", "bash"):
                return subprocess.call(command, env=env)
            if any(arg.endswith("/bin/gateway-horizon-ready") for arg in command):
                event("Horizon readiness " + machine)
                return 1 if (state / "broken-heartbeat").exists() else 0
            if "operations:repair-fence" in command:
                event("repair " + machine)
                return 1 if (state / "broken-repair").exists() else 0
            if "operations:check-cleanup" in command:
                if "--fence-only" in command:
                    event("fence " + machine)
                    return 1 if (state / "broken-fence").exists() else 0
                print('{"status":"checked"}')
                result = state / "cleanup-exit"
                return int(result.read_text()) if result.exists() else 0
            if "gateway:release:cleanup" in command:
                print('{"generations":[]}')
            elif "-r" in command and any("GatewayBus" in arg for arg in command):
                if (state / "broken-bus").exists():
                    return 1
                print("yes" if (state / "bus").exists() else "no")
            elif "-r" in command:
                print("no" if (state / "unconfigured-queue").exists() else "yes")
        elif action == "config" and args[1] == "get":
            machine = args[2]
            if args[3] == "user.orbit.release.commit":
                print(sha if machine == candidate else old)
            elif args[3] == "user.orbit.release.operation":
                owner = state / f"{machine}-operation"
                print(owner.read_text() if owner.exists() else OPERATION)
        elif action == "config" and args[1] == "set":
            for setting in args[3:]:
                key, value = setting.split("=", 1)
                if key == "boot.autostart":
                    (state / f"{args[2]}-boot").write_text(value)
                else:
                    if key == "user.orbit.release.operation":
                        (state / f"{args[2]}-operation").write_text(value)
                    event(f"config {args[2]} {setting}")
        elif action == "snapshot" and args[1] == "list":
            if (state / "broken-snapshot-list").exists():
                return 1
            snapshot = state / "prep-snapshot"
            print(json.dumps([{"name": snapshot.read_text()}] if snapshot.exists() else []))
        elif action == "list":
            if (state / "broken-lookup").exists() or (state / "probe-failed").exists():
                (state / "probe-failed").unlink(missing_ok=True)
                event("incus list failed")
                return 1
            rows = []
            for key, target, commit in (("candidate", candidate, sha), ("former", "gateway-" + old[:12], old),
                                        ("earlier", "gateway-" + EARLIER[:12], EARLIER)):
                if (state / key).exists():
                    boot = state / f"{target}-boot"
                    rows.append({"name": target, "status": (state / key).read_text().strip() or "Running", "config": {
                        "user.orbit.release.operation": OPERATION, "user.orbit.release.target": "gateway",
                        "user.orbit.release.role": "candidate", "user.orbit.release.commit": commit,
                        "boot.autostart": boot.read_text().strip() if boot.exists() else "false",
                    }})
            if (state / "prep").exists():
                origin = state / "prep-from"
                seeded = {"user.orbit.release.seeded-from": origin.read_text(), "user.orbit.release.seed-ready": "true"} \
                    if origin.exists() else {}
                owner = state / "prep-operation"
                if owner.exists():
                    seeded["user.orbit.release.operation"] = owner.read_text()
                rows.append({"name": "prepare-gateway", "status": (state / "prep").read_text().strip() or "Stopped",
                             "config": {"user.orbit.release.target": "gateway", "user.orbit.release.role": "prepare", **seeded}})
            if (state / "orphan").exists():
                rows.append({"name": "gateway-" + "c"*12, "status": "Stopped", "config": {"user.orbit.release.target":"gateway"}})
            print(json.dumps(rows))
        elif action in ("delete", "stop"):
            target = args[1]
            key = {candidate: "candidate", "gateway-" + old[:12]: "former", "prepare-gateway": "prep"}.get(target, "earlier")
            if action == "delete":
                (state / key).unlink()
                event("delete " + key)
                event(f"count {sum((state / name).exists() for name in ('prep', 'candidate', 'former', 'earlier', 'orphan'))}")
                interrupt("after " + key + " deletion")
            else:
                (state / key).write_text("Stopped")
                event("stop " + key)
        else:
            raise ValueError(args)
    elif name == "install":
        return subprocess.call(["/usr/bin/install", *[arg for arg in args if arg not in ("-o", "-g", "orbit")]])
    elif name == "chown":
        pass
    return 0


class GatewayReleaseFixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.home = self.root / "home"
        self.journal = self.root / "var/gateway-release-switch"
        self.inventory = self.home / ".orbit/gateway-containers.json"
        self.upstream = self.root / "caddy/orbit-gateway-upstream.caddy"
        self.state = self.root / "state"
        self.stubs = self.root / "stubs"
        self.libexec = self.root / "libexec"
        for directory in (self.journal, self.inventory.parent, self.upstream.parent, self.state, self.stubs, self.libexec):
            directory.mkdir(parents=True)
        self.mirror = self.home / "shared/orbit.git"
        self.mirror.mkdir(parents=True)
        self.git("init", "--quiet", "--object-format=sha1")
        for name in ("bin/gateway-release-check", "bin/gateway-rollback", CONTROLLER, WORKFLOW,
                     "swamp/scripts/gateway-release-horizons.py", "swamp/scripts/gateway-release-host-check.py"):
            self.copy(name, self.mirror / name)
        ctl = self.mirror / "swamp/scripts/release-container.py"
        ctl.parent.mkdir(parents=True, exist_ok=True)
        ctl.write_text(CTL)
        self.old = self.commit("retained release")
        (self.mirror / "application-version").write_text("serving release")
        self.sha = self.commit("serving release")
        self.candidate = f"gateway-{self.sha[:12]}"
        self.retained = f"gateway-{self.old[:12]}"
        self.checkout = self.home / "releases" / self.sha[:12]
        self.checkout.mkdir(parents=True)
        (self.home / "orbit").symlink_to(self.checkout)
        (self.checkout / "REVISION").write_text(self.sha)
        (self.home / ".orbit/gateway-release.lock").touch()
        self.archive = self.root / "web.zip"
        self.archive.write_bytes(b"fixture")
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        (self.state / "receipt").write_text(json.dumps({
            "repository": "test/orbit", "manifest": {}, "horizon_unit": HORIZON,
            "web": {"digest": "sha256:" + digest, "artifact_id": 1, "size": 7},
        }))
        (self.state / "site").write_text("host")
        (self.state / "events").touch()
        (self.state / "env").write_text("A")
        (self.state / f"host-{HORIZON}").touch()
        (self.state / "prep").write_text("Stopped")

        self.env = {**os.environ, "PATH": f"{self.stubs}:{os.environ['PATH']}",
                    "FIXTURE_ROOT": str(self.root),
                    "FIXTURE_TEST": str(Path(__file__).resolve()),
                    "FIXTURE_SHA": self.sha, "FIXTURE_OLD": self.old}
        self.env.pop("ORBIT_GATEWAY_RELEASE_LOCK_HELD", None)
        self.env.pop("ORBIT_RELEASE_BASE", None)

        for name in ("runuser", "systemctl", "incus", "curl", "chown", "install", "sync", "pgrep"):
            self.make_stub(self.stubs / name)
        for name in ("orbit-gateway-site", "orbit-gateway-unit", "orbit-gateway-environment"):
            self.make_stub(self.libexec / name)

        self.move = self.copy("bin/gateway-container-move", self.root / "move")
        self.rollback = self.copy("bin/gateway-rollback", self.libexec / "orbit-gateway-rollback-host")
        self.console = self.copy("bin/gateway-container-rollback", self.root / "console")
        self.phase = self.libexec / "orbit-gateway-release-phase"
        self.install_phase()
        self.copy("swamp/scripts/gateway-release-drain.sh", self.checkout / "swamp/scripts/gateway-release-drain.sh")
        claim = "swamp/ansible/files/gateway-web/orbit-gateway-scheduler-claim"
        self.copy(claim, self.checkout / claim)

    def install_phase(self, revision=None):
        # Stub preparation work only after the installed phase has checked the
        # selected recovery protocol against the real Git objects.
        prepare = """case "$phase" in
  build) if [[ ${3:-} != true ]]; then echo '{}'; exit; fi ;;
  web) cat >/dev/null; exit ;;
  clone)
    rm -f "$FIXTURE_ROOT/state/prep"
    touch "$FIXTURE_ROOT/state/candidate"
    printf false > "$FIXTURE_ROOT/state/gateway-${sha:0:12}-boot"
    exit ;;
  park-preparation|wait-idle|ready) exit 0 ;;
esac
"""
        marker = "# Cleanup belongs to the current host controller"
        phase = self.source("bin/gateway-release-phase", revision)
        self.phase.write_text(phase.replace(marker, prepare + marker, 1))
        self.phase.chmod(0o755)

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-C", self.mirror, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test", *args],
            text=True,
        ).strip()

    def commit(self, title):
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", title)
        return self.git("rev-parse", "HEAD")

    def make_stub(self, path):
        path.write_text('#!/bin/sh\nexec python3 "$FIXTURE_TEST" --stub "$(basename "$0")" "$@"\n')
        path.chmod(0o755)

    def source(self, name, revision=None):
        # The base override is for reproducing the same tests against the draft.
        base = revision or os.environ.get("GATEWAY_RECOVERY_TEST_BASE")
        if base and name != "swamp/scripts/gateway-release-host-check.py":
            repo = os.environ.get("GATEWAY_RECOVERY_TEST_SOURCE_REPO", ROOT)
            source = subprocess.check_output(["git", "show", f"{base}:{name}"], cwd=repo, text=True)
        else:
            source = (ROOT / name).read_text()
        for original, fixture in {
            "/home/orbit": self.home, "/var/lib/orbit": self.root / "var", "/etc/caddy": self.root / "caddy",
            "/usr/local/libexec": self.libexec,
        }.items():
            source = source.replace(original, str(fixture))
        return source.replace("$EUID", "0").replace("os.geteuid() != 0", "False").replace("info.st_uid != 0", "info.st_uid != os.getuid()")

    def copy(self, name, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(self.source(name))
        path.chmod(0o755)
        return path

    def run_script(self, script, *args, interrupt=""):
        env = {**self.env, "FIXTURE_INTERRUPT": interrupt}
        return subprocess.run(
            [script, *args], check=False, env=env, start_new_session=True, capture_output=True, text=True, timeout=45,
        )

    def run_move(self, interrupt=""):
        return self.run_script(self.move, OPERATION, self.archive, interrupt=interrupt)

    def assert_ok(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def assert_interrupted(self, result):
        self.assertEqual(result.returncode, -signal.SIGKILL, result.stdout + result.stderr)
        self.assertEqual((self.journal / "operation").read_text().strip(), OPERATION)
        self.assertEqual((self.journal / "candidate").read_text().strip(), self.sha)


    def assert_container_serves(self, horizon=HORIZON):
        self.assertEqual((self.state / "site").read_text(), "container")
        self.assertTrue((self.state / f"{self.candidate}-{horizon}").exists())
        self.assertFalse((self.state / f"host-{HORIZON}").exists())
        self.assertTrue((self.state / "candidate").exists())
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.sha)
        self.assertTrue(self.upstream.exists())
        self.assertFalse((self.journal / "operation").exists())

    def serving_former(self):
        # The candidate was promoted from preparation: live, the candidate and, when set, old.
        (self.state / "prep").unlink(missing_ok=True)
        (self.state / f"host-{HORIZON}").unlink(missing_ok=True)
        self.inventory.write_text(json.dumps({"version": 2, "live": self.old, "old": None, "host_retired": True}))
        self.upstream.write_text("vars gateway_release_upstream 10.1.0.3:8080\n")
        (self.state / "site").write_text("container")
        (self.state / "former").touch()
        (self.state / "candidate").touch()
        (self.state / f"{self.retained}-boot").write_text("true")
        for service in (HORIZON, "orbit-gateway-web.service"):
            (self.state / f"{self.retained}-{service}").touch()
        # A release with the scheduler timer: its file, enabled only while it serves.
        (self.state / f"{self.retained}-orbit-gateway-scheduler.timer.unit").touch()

    def switch(self, **kwargs):
        return self.run_script(self.phase, "switch", self.sha, OPERATION, self.old[:12], HORIZON, **kwargs)

    def direct(self, action, *args):
        return self.run_script(self.mirror / CONTROLLER, action, self.sha, OPERATION, *args)

    def assert_at_most_three(self):
        counts = [int(line.split()[1]) for line in (self.state / "events").read_text().splitlines() if line.startswith("count ")]
        self.assertTrue(counts, "no container change was recorded")
        self.assertLessEqual(max(counts), 3, counts)

    def inventory_is(self, live, old, verified=(), earlier=None):
        expected = {"version": 2, "live": live, "old": old, "verified": sorted(verified), "host_retired": True}
        if earlier is not None:
            expected["earlier"] = earlier
        self.assertEqual(json.loads(self.inventory.read_text()), expected)

    def assert_parked(self, key, sha):
        self.assertEqual((self.state / key).read_text(), "Stopped")
        self.assertEqual((self.state / f"gateway-{sha[:12]}-boot").read_text(), "false")
        self.assertFalse((self.state / f"gateway-{sha[:12]}-{HORIZON}").exists())

    def released(self):
        """Serve the new release with the former live stopped as old, as a completed release leaves it."""
        self.serving_former()
        self.assert_ok(self.switch())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        self.assert_ok(self.run_script(self.phase, "retire", self.sha, OPERATION))
        self.inventory_is(self.sha, self.old, verified=(self.sha, self.old))
        self.assertTrue((self.state / "prep").exists())
        self.assert_at_most_three()

    def assert_pending(self, sha):
        self.assertTrue((self.journal / "operation").exists(), "the switch has no recovery marker")
        self.assertEqual((self.journal / "operation").read_text().strip(), OPERATION)
        self.assertEqual((self.journal / "candidate").read_text().strip(), sha)



class GatewayReleaseRecovery(GatewayReleaseFixture):
    def test_main_load_checks_both_rollback_and_forward_targets(self):
        for live, target in ((self.sha, self.old), (self.old, self.sha)):
            with self.subTest(live=live, target=target):
                inventory = {"version": 2, "live": live, "old": target, "host_retired": True}
                self.inventory.write_text(json.dumps(inventory))
                self.assert_ok(self.run_script(self.phase, "check-load", target, OPERATION))
                self.assertEqual(json.loads(self.inventory.read_text()), inventory)
                self.assertFalse((self.journal / "publication").exists())

        incompatible = self.run_script(self.phase, "check-load", EARLIER, OPERATION)
        self.assertIn("gateway.release_recovery_incompatible", incompatible.stderr)
        self.assertNotEqual(incompatible.returncode, 0)
        for marker in ("operation", "reconcile"):
            with self.subTest(marker=marker):
                path = self.journal / marker
                path.touch()
                self.assertNotEqual(self.run_script(self.phase, "check-load", self.sha, OPERATION).returncode, 0)
                path.unlink()

    def test_retained_refusal_fences_recovery_and_publication_across_processes(self):
        self.inventory.write_text(json.dumps({"version": 2, "live": self.sha, "old": self.old, "host_retired": True}))
        lease = self.journal / "retained-refusal"
        publication = (self.sha, OPERATION, "c62d10e9-9861-457b-ac08-339ade1d995e", "false")
        identity = (self.old, OPERATION, "47", self.sha)
        original_inventory = self.inventory.read_text()
        markers = ("operation", "operation.next", "rollback", "rollback.next", "prep-owed", "reconcile")
        for marker in markers:
            with self.subTest(marker=marker):
                path = self.journal / marker
                path.touch()
                self.assertNotEqual(self.run_script(self.phase, "retained-refusal-acquire", *identity).returncode, 0)
                self.assertFalse(lease.exists())
                path.unlink()

        for name, value in (("broken-lookup", ""), ("broken-snapshot-list", ""),
                            ("prep-operation", OPERATION), ("prep-snapshot", f"built-{OPERATION}")):
            with self.subTest(preparation=name):
                path = self.state / name
                path.write_text(value)
                self.assertNotEqual(self.run_script(self.phase, "retained-refusal-acquire", *identity).returncode, 0)
                self.assertFalse(lease.exists())
                path.unlink()

        self.assert_ok(self.run_script(self.phase, "begin-load", *publication))
        legacy = self.run_script(self.phase, "check-load", self.sha, OPERATION)
        self.assertNotEqual(legacy.returncode, 0)
        self.assertIn("A Swamp run owns Gateway workflow publication", legacy.stderr)
        self.assertNotEqual(self.run_script(self.phase, "retained-refusal-acquire", *identity).returncode, 0)
        self.assertFalse(lease.exists())
        self.assertNotEqual(self.run_script(self.phase, "end-load", *publication[:2],
                                          "817637c6-c1f2-4e49-8a5c-8a05ed8ad1aa", "false").returncode, 0)
        self.assertTrue((self.journal / "publication").exists())
        self.assertNotEqual(self.run_script(self.console, self.old[:12]).returncode, 0)
        self.assert_ok(self.run_script(self.phase, "end-load", *publication))
        self.assertFalse((self.journal / "publication").exists())

        self.assert_ok(self.run_script(self.phase, "retained-refusal-acquire", *identity))
        self.assert_ok(self.run_script(self.phase, "retained-refusal-acquire", *identity))
        for script, args in (
            (self.console, (self.old[:12],)),
            (self.phase, ("begin-load", *publication)),
            (self.phase, ("check-load", self.sha, OPERATION)),
            (self.phase, ("reconcile-begin", self.sha, OPERATION)),
        ):
            with self.subTest(script=script, args=args):
                result = self.run_script(script, *args)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("retained Gateway refusal owns this release generation", result.stderr)
                self.assertTrue(lease.is_file())
                self.assertEqual(self.inventory.read_text(), original_inventory)

        self.assertNotEqual(self.run_script(self.phase, "retained-refusal-release", self.old, OPERATION, "48", self.sha).returncode, 0)
        self.assertTrue(lease.is_file())

        self.inventory.write_text(original_inventory + "\n")
        self.assertNotEqual(self.run_script(self.phase, "retained-refusal-release", *identity).returncode, 0)
        self.assertTrue(lease.is_file())
        self.inventory.write_text(original_inventory)
        self.assert_ok(self.run_script(self.phase, "retained-refusal-release", *identity))
        self.assertFalse(lease.exists())
        self.assert_ok(self.run_script(self.phase, "begin-load", *publication))
        self.assert_ok(self.run_script(self.phase, "end-load", *publication))

    def test_first_move_publishes_before_draining_host_horizon(self):
        self.assert_ok(self.run_move())
        events = (self.state / "events").read_text()
        self.assertLess(events.index("site container"), events.index("drain host"))
        self.assertLess(events.index("start " + self.candidate + " " + HORIZON), events.index("drain host"))
        self.assert_container_serves()
        self.assertEqual(json.loads(self.inventory.read_text()), {"version":2, "host_retired":True, "old":None,
                                                                  "verified":[self.sha], "live":self.sha})
        self.assertTrue((self.state / "prep").exists())
        self.assert_at_most_three()

    def test_interruption_after_caddy_publication_republishes_only_the_candidate(self):
        self.assert_interrupted(self.run_move("after container switch"))
        self.assertFalse(self.inventory.exists())
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assert_container_serves()
        self.assertNotIn("site host", (self.state / "events").read_text())

    def test_precommit_candidate_configuration_failure_keeps_the_previous_live(self):
        self.serving_former()
        (self.state / "broken-config").touch()
        self.assertNotEqual(self.switch().returncode, 0)
        self.assertFalse((self.journal / "operation").exists())
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.old)
        self.assertTrue((self.state / f"{self.retained}-{HORIZON}").exists())
        self.assertFalse((self.state / f"{self.candidate}-{HORIZON}").exists())

    def test_interrupted_drain_with_a_failing_public_check_keeps_the_verified_former_as_old(self):
        self.serving_former()
        self.assert_ok(self.switch())
        (self.state / f"broken-public-container-{self.sha}").touch()
        self.assertNotEqual(self.run_script(self.phase, "public-ready", self.sha, OPERATION).returncode, 0)
        self.assert_interrupted(self.run_script(self.phase, "retire", self.sha, OPERATION, interrupt=f"before {self.retained} drain"))
        self.assertTrue((self.state / "former").exists())
        result = self.run_script(self.console, "--recover")
        self.assertIn("public check failed", result.stderr)
        self.assert_parked("former", self.old)
        self.assert_container_serves()
        self.inventory_is(self.sha, self.old, verified=(self.old,))
        self.assert_at_most_three()

    def test_crash_after_parking_the_former_finishes_with_it_as_old(self):
        self.serving_former()
        self.assert_ok(self.switch())
        self.assert_interrupted(self.run_script(self.phase, "retire", self.sha, OPERATION, interrupt="after former stop"))
        self.assert_parked("former", self.old)
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assert_container_serves()
        self.assert_parked("former", self.old)
        self.assertNotIn("delete former", (self.state / "events").read_text())
        self.assertEqual(json.loads(self.inventory.read_text())["old"], self.old)

    def test_configuration_refresh_and_background_desired_state_survive_the_switch(self):
        self.serving_former()
        (self.state / "env").write_text("B")
        self.assert_ok(self.switch())
        self.assertEqual((self.state / (self.candidate + "-worker")).read_text(), "B")
        self.assertTrue((self.state / f"{self.retained}-{HORIZON}").exists())
        self.assert_ok(self.run_script(self.phase, "start-horizon", self.sha, OPERATION, HORIZON))
        self.assert_ok(self.run_script(self.phase, "retire", self.sha, OPERATION))
        self.assertFalse((self.state / f"{self.retained}-{HORIZON}").exists())
        self.assert_parked("former", self.old)

    def test_recovery_keeps_former_consumers_when_the_new_horizon_fails(self):
        self.serving_former()
        self.assert_ok(self.switch())
        failed = self.state / "broken-horizon"
        failed.touch()
        self.assertNotEqual(self.run_script(self.console, "--recover").returncode, 0)
        self.assert_pending(self.sha)
        self.assertTrue((self.state / f"{self.retained}-{HORIZON}").exists())
        self.assertTrue((self.state / "former").exists())
        failed.unlink()
        unconfigured = self.state / "unconfigured-queue"
        unconfigured.touch()
        result = self.run_script(self.console, "--recover")
        self.assertIn("former fallback Horizon was active", result.stderr)
        self.assert_pending(self.sha)
        self.assertTrue((self.state / f"{self.retained}-{HORIZON}").exists())
        unconfigured.unlink()
        heartbeat = self.state / "broken-heartbeat"
        heartbeat.touch()
        self.assertNotEqual(self.run_script(self.console, "--recover").returncode, 0)
        self.assertTrue((self.state / f"{self.candidate}-{HORIZON}").exists())
        self.assertTrue((self.state / f"{self.retained}-{HORIZON}").exists())
        self.assert_pending(self.sha)
        heartbeat.unlink()
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assert_container_serves()
        self.assert_parked("former", self.old)

    def test_admission_fence_failure_preserves_the_current_route_and_a_recoverable_target(self):
        self.serving_former()
        failed = self.state / "broken-fence"
        failed.touch()
        self.assertNotEqual(self.switch().returncode, 0)
        self.assert_pending(self.sha)
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.old)
        self.assertTrue((self.state / f"{self.retained}-{HORIZON}").exists())
        failed.unlink()
        self.assert_ok(self.switch())
        events = (self.state / "events").read_text()
        self.assertLess(events.index("fence " + self.candidate), events.index("site container"))
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assertEqual((self.state / "events").read_text().count("fence " + self.candidate), 3)

    def test_the_serving_release_repairs_the_fence_right_after_it_publishes_on_switch_and_recover(self):
        self.serving_former()
        (self.state / "broken-repair").touch()
        # A failed repair never fails the switch; the scheduler repairs later.
        self.assert_ok(self.switch())
        events = (self.state / "events").read_text()
        self.assertLess(events.index("site container"), events.index("repair " + self.candidate))
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.sha)
        (self.state / "broken-repair").unlink()
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assertEqual((self.state / "events").read_text().count("repair " + self.candidate), 2)

    def test_cleanup_refuses_a_replayed_receipt_of_an_earlier_handover_of_the_same_commit(self):
        self.released()
        cleanup = lambda operation: self.run_script(self.phase, "cleanup-versions", self.sha, operation)
        self.assert_ok(cleanup(OPERATION))
        # A later handover of the same commit records its own Operation; the first receipt no longer speaks for live.
        (self.journal / "last-operation").write_text("99\n")
        before = (self.state / "events").read_text()
        replayed = cleanup(OPERATION)
        self.assertNotEqual(replayed.returncode, 0)
        self.assertIn("earlier handover", replayed.stderr)
        self.assertNotIn("checked", replayed.stdout)
        self.assertEqual((self.state / "events").read_text(), before)

    def test_the_handover_marker_holds_from_the_fence_until_the_inventory_names_the_candidate(self):
        marker = self.home / ".orbit/gateway-handover"
        self.serving_former()
        # A switch whose fence fails before routing leaves the outgoing release live and removes the marker.
        (self.state / "broken-fence").touch()
        self.assertNotEqual(self.switch().returncode, 0)
        self.assertIn("fence " + self.candidate, (self.state / "events").read_text())
        self.assertFalse(marker.exists())
        (self.state / "broken-fence").unlink()
        # Routed, inventory not yet written: the marker stays while the inventory still names the outgoing release.
        self.assertEqual(self.switch(interrupt="after container switch").returncode, -signal.SIGKILL)
        self.assertEqual(marker.read_text().split(), [OPERATION, self.sha])
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.old)
        # A --recover whose fence fails keeps the marker that the routed switch left.
        (self.state / "broken-fence").touch()
        self.assertNotEqual(self.run_script(self.console, "--recover").returncode, 0)
        self.assertEqual(marker.read_text().split(), [OPERATION, self.sha])
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.old)
        (self.state / "broken-fence").unlink()
        # A successful --recover publishes the inventory naming the candidate, then removes the marker and repairs.
        self.assert_ok(self.run_script(self.console, "--recover"))
        self.assertFalse(marker.exists())
        events = (self.state / "events").read_text()
        self.assertEqual(json.loads(self.inventory.read_text())["live"], self.sha)
        self.assertIn("repair " + self.candidate, events)

    def test_cleanup_reports_deferred_and_propagates_other_failures(self):
        code = self.state / "cleanup-exit"
        # A failed cleanup check only defers cleanup Tasks; it never fails the first move after traffic switched.
        code.write_text("31")
        moved = self.run_move()
        self.assert_ok(moved)
        self.assertIn("cleanup Tasks wait for the next verified release", moved.stderr)
        code.write_text("75")
        result = self.run_script(self.phase, "cleanup-versions", self.sha, OPERATION)
        self.assert_ok(result)
        self.assertEqual(json.loads(result.stdout), {"status":"checked"})
        code.write_text("31")
        self.assertEqual(self.run_script(self.phase, "cleanup-versions", self.sha, OPERATION).returncode, 31)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--stub"]:
        sys.exit(stub(sys.argv[2], sys.argv[3:]))
    unittest.main()
