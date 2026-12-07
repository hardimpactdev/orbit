"""Checks for workflows/workflow-node-bootstrap.yaml.

Run from swamp/ with a signed-in Swamp on PATH (or SWAMP=/path/to/swamp):

    python3 -m unittest -v tests/test_node_bootstrap.py

The sshd and systemd checks run when sshd and systemd-analyze exist. With ORBIT_TEST_DOCKER=1 the tests also run in
throwaway Ubuntu 24.04 containers: the SSH hardening script on its own, and the whole workflow through Swamp against a
container with sshd and a runtime folder mounted read-only. Every check runs with the default name prefix and with
SHARED_PREFIX, the one nodes shared with the running Orbit use.
"""

import json
import os
import shutil
import subprocess
import tempfile
import textwrap
import unittest
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SWAMP = os.environ.get("SWAMP", "swamp")
SWAMP_ENV = dict(os.environ, SWAMP_NO_UPDATE_CHECK="1", SWAMP_NO_TELEMETRY="1")
# Example prefixes for nodes shared with the running Orbit (see README.md).
SHARED_PREFIX = "orbit-omega"
SHARED_SUBJECT_PREFIX = "omega"
INPUTS = {
    "host": "10.0.0.5",
    "ssh_identity_file": "/tmp/id_ed25519",
    "node": "app-dev",
    "nats_url": "nats://10.0.0.1:4222",
    "nats_credentials_file": "/tmp/nats.nkey",
    "public_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA orbit@test",
}
HARDEN = "Harden SSH"


def last_json(out):
    # Extension auto-resolution may print JSON events before the final object.
    start = out.rfind("\n{\n") + 1 if "\n{\n" in out else out.find("{")
    return json.loads(out[start:])


def swamp(*args):
    result = subprocess.run([SWAMP, *args, "--json"], cwd=ROOT, env=SWAMP_ENV, capture_output=True, text=True)
    if result.returncode or "{" not in result.stdout:
        raise AssertionError(f"swamp {' '.join(args)} failed ({result.returncode}):\n{result.stdout}\n{result.stderr}")
    return last_json(result.stdout)


def run_workflow(inputs, timeout=600):
    result = subprocess.run([SWAMP, "workflow", "run", "node-bootstrap", "--json", "--stdin"], cwd=ROOT, env=SWAMP_ENV,
                            input=json.dumps(inputs), capture_output=True, text=True, timeout=timeout)
    run = last_json(result.stdout)
    return result.returncode, {s["name"]: s for job in run["jobs"] for s in job["steps"]}


def evaluate(**overrides):
    args = ["workflow", "evaluate", "node-bootstrap"]
    for key, value in {**INPUTS, **overrides}.items():
        args += ["--input", f"{key}={value}"]
    return {step["name"]: step for step in swamp(*args)["jobs"][0]["steps"]}


def global_args(steps, name):
    return steps[name]["task"]["globalArgs"]


class DefaultPrefix(unittest.TestCase):
    """Runs every check with the default inputs: Orbit names."""

    prefix = "orbit"
    subject_prefix = "orbit"
    overrides = {}

    @classmethod
    def setUpClass(cls):
        cls.steps = evaluate(**cls.overrides)

    def test_validates(self):
        report = swamp("workflow", "validate", "node-bootstrap")
        rows = report.get("workflows", [report])
        self.assertTrue(all(row["passed"] for row in rows), json.dumps(report, indent=2))

    def test_env_file(self):
        env = global_args(self.steps, "Write the agent environment")
        self.assertEqual(env["path"], f"/etc/{self.prefix}/agent.env")
        self.assertEqual(env["mode"], "0600")
        self.assertEqual(env["content"], "ORBIT_NATS_URL=nats://10.0.0.1:4222\n"
                         f"ORBIT_NATS_CREDENTIALS=/etc/{self.prefix}/nats.nkey\nORBIT_NODE=app-dev\n"
                         f"ORBIT_SUBJECT_PREFIX={self.subject_prefix}\nORBIT_AGENT_UNIT={self.prefix}-agent.service\n"
                         f"ORBIT_NAME_PREFIX={self.prefix}\nORBIT_HTTP_PORT=80\nORBIT_HTTPS_PORT=443\n")

    def test_env_file_carries_the_caddy_ports(self):
        env = global_args(evaluate(**self.overrides, http_port=8480, https_port=8443), "Write the agent environment")
        self.assertTrue(env["content"].endswith("ORBIT_HTTP_PORT=8480\nORBIT_HTTPS_PORT=8443\n"), env["content"])

    def test_first_run_connects_as_root_later_runs_as_orbit(self):
        for user, become, steps in (("root", False, self.steps), ("orbit", True, evaluate(**self.overrides, ssh_user="orbit"))):
            for name, step in steps.items():
                if step["task"]["type"] == "assert":
                    continue
                args = step["task"]["globalArgs"]
                want = ("orbit", False) if name == "Prove the login user" else (user, become)
                self.assertEqual((args["nodeHost"], args["nodePort"], args["nodeUser"], args["become"]), ("10.0.0.5", 22, *want), name)

    def test_login_user_key_and_sudo(self):
        user = global_args(self.steps, "Create the login user")
        self.assertEqual((user["username"], user["home"], user["shell"]), ("orbit", "/home/orbit", "/bin/bash"))
        self.assertNotIn("system", user)
        key = global_args(self.steps, "Install the login user's key")
        self.assertEqual((key["user"], key["key"]), ("orbit", INPUTS["public_key"]))
        sudo = global_args(self.steps, "Grant the login user sudo")["command"]
        self.assertIn(f"rule=/etc/sudoers.d/{self.prefix}-orbit\n", sudo)
        self.assertIn("want='orbit ALL=(ALL) NOPASSWD: ALL'\n", sudo)
        self.assertIn("visudo -cf", sudo)

    def test_root_login_is_disabled_last_and_only_after_the_proof(self):
        deps = {name: {d["step"] for d in step.get("dependsOn") or []} for name, step in self.steps.items()}

        def ancestors(name):
            seen, todo = set(), list(deps[name])
            while todo:
                step = todo.pop()
                if step not in seen:
                    seen.add(step)
                    todo += deps[step]
            return seen

        self.assertEqual(ancestors(HARDEN), set(self.steps) - {HARDEN})
        self.assertIn("Prove the login user", deps[HARDEN])

    def test_names_follow_the_prefix(self):
        p = self.prefix
        for name, path in {"Create the config folder": f"/etc/{p}", "Stage the SSH hardening": f"/etc/{p}/sshd-hardening.conf"}.items():
            self.assertEqual(global_args(self.steps, name)["path"], path, name)
        for name in ("Install and start the agent unit", "Restart the agent"):
            self.assertEqual(global_args(self.steps, name)["service"], f"{p}-agent.service", name)
        self.assertIn(f"dst=/etc/ssh/sshd_config.d/01-{p}.conf\n", global_args(self.steps, HARDEN)["command"])
        self.assertIn(f"unit={p}-agent.service\n", global_args(self.steps, "Check the agent runs")["command"])
        for name, step in self.steps.items():
            if step["task"]["type"] == "behavior":
                self.assertTrue(step["task"]["behaviorName"].startswith(p + "-"), name)

    def test_agent_runs_from_the_runtime_folder(self):
        binary = f"/opt/{self.prefix}-runtime/current/bin/orbit-agent"
        self.assertIn(f"bin={binary}\n", global_args(self.steps, "Find the agent in the runtime folder")["command"])
        unit = global_args(self.steps, "Install and start the agent unit")["unitFile"]
        self.assertIn(f"ExecStart={binary}\n", unit)
        for name, step in self.steps.items():
            if name != "Install the NATS credentials":
                self.assertNotIn(step["task"].get("modelType"), ("@swamp/cfgmgmt/fetch", "@swamp/cfgmgmt/copy_file"), name)

    def test_installs_the_nats_credentials_root_only_before_the_agent_starts(self):
        step = self.steps["Install the NATS credentials"]
        self.assertEqual(step["task"]["modelType"], "@swamp/cfgmgmt/copy_file")
        args = step["task"]["globalArgs"]
        self.assertEqual((args["source"], args["path"], args["owner"], args["group"], args["mode"], args["ensure"]),
                         ("/tmp/nats.nkey", f"/etc/{self.prefix}/nats.nkey", "root", "root", "0600", "present"))
        unit_deps = {d["step"] for d in self.steps["Install and start the agent unit"]["dependsOn"]}
        self.assertIn("Install the NATS credentials", unit_deps)
        self.assertIn('["Install the NATS credentials", "Write the agent environment", "Install and start the agent unit"]',
                      (ROOT / "workflows/workflow-node-bootstrap.yaml").read_text())

    def test_installs_gnupg_by_package_state(self):
        command = global_args(self.steps, "Install gnupg")["command"]
        self.assertIn("dpkg-query -W -f '${db:Status-Status}' gnupg", command)
        self.assertIn("install -y -q --no-install-recommends gnupg", command)

    def test_refuses_bad_inputs_before_connecting(self):
        # 192.0.2.1 is TEST-NET-1: nothing answers there, so a step that tried to connect would hang or fail.
        cases = ({"ssh_user": "ubuntu;id"}, {"login_user": "root"}, {"login_user": "orbit;id"}, {"node": "app.dev"},
                 {"nats_url": "nats://x\nORBIT_NODE=evil"}, {"public_key": INPUTS["public_key"] + "\nssh-ed25519 AAAAB evil"},
                 {"name_prefix": "../etc"}, {"name_prefix": "Orbit"}, {"name_prefix": "orbit-"},
                 {"name_prefix": "orbit x"}, {"name_prefix": "o" * 33}, {"subject_prefix": "a.b"},
                 {"http_port": 0}, {"https_port": 65536}, {"http_port": 443},
                 {"nats_credentials_file": "/tmp/a b"}, {"nats_credentials_file": "/tmp/x'y"})
        for bad in cases:
            with self.subTest(bad=bad):
                code, steps = run_workflow({**INPUTS, **self.overrides, "host": "192.0.2.1", **bad}, timeout=120)
                self.assertNotEqual(code, 0)
                self.assertEqual(steps["Check the inputs"]["status"], "failed")
                self.assertEqual([n for n, s in steps.items() if n != "Check the inputs" and s["status"] != "skipped"], [])

    @unittest.skipUnless(shutil.which("systemd-analyze"), "systemd-analyze missing")
    def test_unit_file_verifies(self):
        unit = global_args(self.steps, "Install and start the agent unit")
        self.assertIn("Restart=always", unit["unitFile"])
        self.assertIn("User=root", unit["unitFile"])
        with tempfile.TemporaryDirectory() as tmp:
            env = Path(tmp, "agent.env")
            env.write_text("ORBIT_NODE=x\n")
            text = (unit["unitFile"]
                    .replace(f"/opt/{self.prefix}-runtime/current/bin/orbit-agent", shutil.which("true"))
                    .replace(f"/etc/{self.prefix}/agent.env", str(env)))
            path = Path(tmp, unit["service"])
            path.write_text(text)
            result = subprocess.run(["systemd-analyze", "verify", "--man=no", str(path)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn(path.name, result.stderr)

    @unittest.skipUnless(Path("/usr/sbin/sshd").exists() and shutil.which("ssh-keygen"), "sshd missing")
    def test_sshd_dropin_is_accepted(self):
        dropin = global_args(self.steps, "Stage the SSH hardening")["content"]
        with tempfile.TemporaryDirectory() as tmp:
            key = Path(tmp, "host_key")
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
            Path(tmp, "dropin.conf").write_text(dropin)
            config = Path(tmp, "sshd_config")
            config.write_text(f"Include {tmp}/dropin.conf\nHostKey {key}\nPermitRootLogin yes\n")
            effective = subprocess.run(["/usr/sbin/sshd", "-T", "-f", str(config), "-C", "user=root,host=h,addr=127.0.0.1"],
                                       capture_output=True, text=True)
            if "privilege separation" in effective.stderr:
                self.skipTest("sshd needs /run/sshd")
            self.assertEqual(effective.returncode, 0, effective.stderr)
            self.assertIn("permitrootlogin no", effective.stdout.splitlines())


class SharedPrefix(DefaultPrefix):
    """Runs every check with the prefixes a node shared with the running Orbit uses."""

    prefix = SHARED_PREFIX
    subject_prefix = SHARED_SUBJECT_PREFIX
    overrides = {"name_prefix": SHARED_PREFIX, "subject_prefix": SHARED_SUBJECT_PREFIX}


DOCKER = os.environ.get("ORBIT_TEST_DOCKER") == "1" and shutil.which("docker")
IMAGE = "ubuntu:24.04"
# A systemctl stand-in: the containers run sshd without systemd. It reports every unit as loaded and active and turns an
# ssh reload into a SIGHUP of sshd.
SYSTEMCTL = """#!/bin/sh
echo "$@" >> /var/log/systemctl.log
case "$*" in
  show*--property=*) printf 'LoadState=loaded\\nActiveState=active\\nUnitFileState=enabled\\n' ;;
  show*ActiveEnterTimestampMonotonic*) echo 1 ;;
  is-active*) echo active ;;
  *reload*ssh.service*) kill -HUP "$(cat /run/sshd.pid)" ;;
esac
exit 0
"""


@unittest.skipUnless(DOCKER, "set ORBIT_TEST_DOCKER=1")
class HardenSsh(unittest.TestCase):
    """Runs the Harden SSH command as root in a throwaway Ubuntu container."""

    prefix = "orbit"
    overrides = {}

    @classmethod
    def setUpClass(cls):
        steps = evaluate(**cls.overrides)
        cls.dropin = global_args(steps, "Stage the SSH hardening")["content"]
        cls.command = global_args(steps, HARDEN)["command"]

    def run_case(self, prepare):
        script = textwrap.dedent("""
            set -e
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -qq >/dev/null && apt-get install -y -qq openssh-server >/dev/null
            printf '#!/bin/sh\\necho "$@" >> /tmp/systemctl.log\\n' > /usr/local/bin/systemctl && chmod +x /usr/local/bin/systemctl
            useradd -m -s /bin/bash orbit
            mkdir -p "/etc/$PREFIX"
        """) + prepare + textwrap.dedent("""
            cat > "/etc/$PREFIX/sshd-hardening.conf" <<'DROPIN'
            {dropin}DROPIN
            set +e
            sh -c "$HARDEN"; echo "first=$?"
            sh -c "$HARDEN"; echo "second=$?"
            echo "dropin=$(test -e "/etc/ssh/sshd_config.d/01-$PREFIX.conf" && echo present || echo absent)"
            echo "reloads=$(grep -c reload /tmp/systemctl.log 2>/dev/null || echo 0)"
        """).replace("{dropin}", self.dropin)
        result = subprocess.run(["docker", "run", "--rm", "-e", "HARDEN", "-e", "PREFIX", IMAGE, "bash", "-c", script],
                                env=dict(os.environ, HARDEN=self.command, PREFIX=self.prefix), capture_output=True, text=True, timeout=600)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_applies_once_then_stays(self):
        out = self.run_case("")
        self.assertIn("changed\nfirst=0", out)
        self.assertIn("unchanged\nsecond=0", out)
        self.assertIn("dropin=present", out)
        self.assertIn("reloads=1", out)

    def test_rolls_back_when_key_login_would_break(self):
        out = self.run_case("echo 'AuthenticationMethods publickey,password' >> /etc/ssh/sshd_config\n")
        self.assertIn("first=1", out)
        self.assertIn("dropin=absent", out)
        self.assertIn("reloads=0", out)

    def test_rolls_back_when_an_earlier_file_wins(self):
        out = self.run_case("echo 'PermitRootLogin yes' > /etc/ssh/sshd_config.d/00-site.conf\n")
        self.assertIn("first=1", out)
        self.assertIn("dropin=absent", out)


class HardenSshShared(HardenSsh):
    prefix = SHARED_PREFIX
    overrides = {"name_prefix": SHARED_PREFIX}


@unittest.skipUnless(DOCKER, "set ORBIT_TEST_DOCKER=1")
class FreshNode(unittest.TestCase):
    """Runs the whole workflow through Swamp against a fresh Ubuntu container reached as root.

    The container runs sshd, with the runtime folder mounted read-only the way Orbit mounts /opt/orbit-runtime into
    Instance containers, and the systemctl stand-in above.
    """

    prefix = "orbit"
    overrides = {}

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.key = self.tmp / "id_ed25519"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "orbit@test", "-f", str(self.key)], check=True)
        self.public_key = self.key.with_suffix(".pub").read_text().strip()
        runtime = self.tmp / "runtime"
        (runtime / "v1/bin").mkdir(parents=True)
        agent = runtime / "v1/bin/orbit-agent"
        agent.write_text("#!/bin/sh\nexec sleep infinity\n")
        agent.chmod(0o755)
        (runtime / "current").symlink_to("v1")
        runtime.chmod(0o755)
        self.credentials = self.tmp / "nats.nkey"
        self.credentials.write_text("SUTESTSEED\n")
        self.credentials.chmod(0o600)
        (self.tmp / "systemctl").write_text(SYSTEMCTL)
        self.name = f"orbit-bootstrap-test-{uuid.uuid4().hex[:8]}"
        boot = ("set -e; export DEBIAN_FRONTEND=noninteractive; apt-get update -qq >/dev/null;"
                " apt-get install -y -qq openssh-server sudo >/dev/null; install -m 0755 /seed/systemctl /usr/local/bin/systemctl;"
                " install -d -m 0700 /root/.ssh; install -m 0600 /seed/id_ed25519.pub /root/.ssh/authorized_keys;"
                " mkdir -p /run/sshd; echo 'PermitRootLogin prohibit-password' > /etc/ssh/sshd_config.d/50-test.conf;"
                " touch /tmp/ready; exec /usr/sbin/sshd -D -e")
        subprocess.run(["docker", "run", "-d", "--name", self.name, "-v", f"{self.tmp}:/seed:ro",
                        "-v", f"{runtime}:/opt/{self.prefix}-runtime:ro", IMAGE, "bash", "-c", boot],
                       check=True, capture_output=True)
        self.addCleanup(subprocess.run, ["docker", "rm", "-f", self.name], capture_output=True)
        for _ in range(300):
            if subprocess.run(["docker", "exec", self.name, "test", "-e", "/tmp/ready"], capture_output=True).returncode == 0:
                break
            subprocess.run(["sleep", "1"])
        self.host = subprocess.run(["docker", "inspect", "-f", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", self.name],
                                   check=True, capture_output=True, text=True).stdout.strip()
        # Swamp accepts the host key into ~/.ssh/known_hosts. Drop this throwaway address's entry before and after.
        subprocess.run(["ssh-keygen", "-R", self.host], capture_output=True)
        self.addCleanup(subprocess.run, ["ssh-keygen", "-R", self.host], capture_output=True)

    def inputs(self, **extra):
        return {**INPUTS, **self.overrides, "host": self.host, "ssh_identity_file": str(self.key),
                "nats_credentials_file": str(self.credentials), "public_key": self.public_key, **extra}

    def ssh(self, user):
        return subprocess.run(["ssh", "-i", str(self.key), "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=no",
                               "-o", "UserKnownHostsFile=/dev/null", "-o", "ControlPath=none", "-o", "ConnectTimeout=10",
                               f"{user}@{self.host}", "sudo -n id -un"], capture_output=True, text=True).returncode

    def in_container(self, *argv):
        return subprocess.run(["docker", "exec", self.name, *argv], capture_output=True, text=True).stdout

    def test_first_run_as_root_then_as_orbit(self):
        code, steps = run_workflow(self.inputs())
        self.assertEqual(code, 0, {n: (s["status"], s.get("error")) for n, s in steps.items()})
        self.assertEqual(self.in_container("cat", f"/etc/sudoers.d/{self.prefix}-orbit"), "orbit ALL=(ALL) NOPASSWD: ALL\n")
        self.assertEqual(self.in_container("stat", "-c", "%a %U", f"/etc/sudoers.d/{self.prefix}-orbit"), "440 root\n")
        self.assertEqual(self.in_container("getent", "passwd", "orbit").split(":")[5:], ["/home/orbit", "/bin/bash\n"])
        unit = self.in_container("cat", f"/etc/systemd/system/{self.prefix}-agent.service")
        self.assertIn(f"ExecStart=/opt/{self.prefix}-runtime/current/bin/orbit-agent\n", unit)
        self.assertEqual(self.in_container("stat", "-c", "%a %U", f"/etc/{self.prefix}/nats.nkey"), "600 root\n")
        self.assertEqual(self.in_container("sshd", "-T", "-C", "user=root,host=h,addr=127.0.0.1").count("permitrootlogin no"), 1)
        self.assertEqual(self.ssh("root"), 255, "root login still works")
        self.assertEqual(self.ssh("orbit"), 0, "orbit cannot log in and sudo")
        self.assertEqual(self.in_container("dpkg-query", "-W", "-f=${db:Status-Status}", "gnupg"), "installed")
        # Later runs connect as orbit and change nothing in SSH. A held gnupg counts as installed: apt-get, which now
        # fails, never runs.
        self.in_container("apt-mark", "hold", "gnupg")
        self.in_container("ln", "-s", "/bin/false", "/usr/local/sbin/apt-get")
        code, steps = run_workflow(self.inputs(ssh_user="orbit"))
        self.assertEqual(code, 0, {n: (s["status"], s.get("error")) for n, s in steps.items()})
        self.assertEqual(self.in_container("grep", "-c", "reload-or-restart ssh", "/var/log/systemctl.log"), "1\n")

    def test_root_login_stays_when_orbit_cannot_log_in(self):
        other = self.tmp / "other"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(other)], check=True)
        code, steps = run_workflow(self.inputs(public_key=other.with_suffix(".pub").read_text().strip()))
        self.assertNotEqual(code, 0)
        self.assertEqual(steps["Prove the login user"]["status"], "failed")
        self.assertEqual(steps[HARDEN]["status"], "skipped")
        self.assertEqual(self.in_container("ls", "/etc/ssh/sshd_config.d"), "50-test.conf\n")
        self.assertEqual(self.ssh("root"), 0, "root login was lost")

    def test_root_login_stays_without_harden_ssh(self):
        code, steps = run_workflow(self.inputs(harden_ssh=False))
        self.assertEqual(code, 0, {n: (s["status"], s.get("error")) for n, s in steps.items()})
        self.assertEqual(steps["Check the agent runs"]["status"], "succeeded")
        self.assertEqual(steps[HARDEN]["status"], "skipped")
        self.assertEqual(self.in_container("ls", "/etc/ssh/sshd_config.d"), "50-test.conf\n")
        self.assertEqual(self.ssh("root"), 0, "root login was lost")
        self.assertEqual(self.ssh("orbit"), 0, "orbit cannot log in and sudo")

    def test_runtime_folder_without_the_agent_stops_the_run(self):
        (self.tmp / "runtime/v1/bin/orbit-agent").unlink()
        code, steps = run_workflow(self.inputs())
        self.assertNotEqual(code, 0)
        self.assertEqual(steps["Find the agent in the runtime folder"]["status"], "failed")
        self.assertEqual(steps[HARDEN]["status"], "skipped")


class FreshNodeShared(FreshNode):
    prefix = SHARED_PREFIX
    overrides = {"name_prefix": SHARED_PREFIX, "subject_prefix": SHARED_SUBJECT_PREFIX}


if __name__ == "__main__":
    unittest.main()
