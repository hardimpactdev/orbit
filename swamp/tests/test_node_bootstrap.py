"""Checks for workflows/workflow-node-bootstrap.yaml.

Run from swamp/ with a signed-in Swamp on PATH (or SWAMP=/path/to/swamp):

    python3 -m unittest -v tests/test_node_bootstrap.py

The sshd and systemd checks run when sshd and systemd-analyze exist. The SSH
hardening script runs in throwaway Docker containers when OMEGA_TEST_DOCKER=1.
"""

import json
import os
import shutil
import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SWAMP = os.environ.get("SWAMP", "swamp")
SHA = "a" * 64
INPUTS = {
    "host": "10.0.0.5",
    "ssh_user": "ubuntu",
    "ssh_identity_file": "/tmp/id_ed25519",
    "node": "app-dev",
    "nats_url": "nats://10.0.0.1:4222",
    "agent_source": "https://example.com/orbit-omega-agent",
    "orbit_omega_public_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA omega@test",
}


def swamp(*args):
    env = dict(os.environ, SWAMP_NO_UPDATE_CHECK="1", SWAMP_NO_TELEMETRY="1")
    result = subprocess.run([SWAMP, *args, "--json"], cwd=ROOT, env=env, capture_output=True, text=True)
    out = result.stdout
    # Extension auto-resolution may print JSON events before the final object.
    start = out.rfind('\n{\n') + 1 if '\n{\n' in out else out.find("{")
    if result.returncode or start < 0:
        raise AssertionError(f"swamp {' '.join(args)} failed ({result.returncode}):\n{out}\n{result.stderr}")
    return json.loads(out[start:])


def evaluate(**overrides):
    inputs = {**INPUTS, **overrides}
    args = ["workflow", "evaluate", "node-bootstrap"]
    for key, value in inputs.items():
        args += ["--input", f"{key}={value}"]
    steps = swamp(*args)["jobs"][0]["steps"]
    return {step["name"]: step for step in steps}


def global_args(steps, name):
    return steps[name]["task"]["globalArgs"]


class Workflow(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.steps = evaluate()

    def test_validates(self):
        report = swamp("workflow", "validate", "node-bootstrap")
        rows = report.get("workflows", [report])
        self.assertTrue(all(row["passed"] for row in rows), json.dumps(report, indent=2))

    def test_env_file(self):
        env = global_args(self.steps, "Write the agent environment")
        self.assertEqual(env["path"], "/etc/orbit-omega/agent.env")
        self.assertEqual(env["mode"], "0600")
        self.assertEqual(env["content"], "OMEGA_NATS_URL=nats://10.0.0.1:4222\nOMEGA_NODE=app-dev\n")

    def test_connects_as_given_user(self):
        for name, step in self.steps.items():
            if step["task"]["type"] != "assert":
                args = step["task"]["globalArgs"]
                self.assertEqual((args["nodeHost"], args["nodeUser"], args["nodePort"], args["become"]),
                                 ("10.0.0.5", "ubuntu", 22, True), name)

    def test_orbit_omega_user_and_key(self):
        user = global_args(self.steps, "Create the orbit-omega user")
        self.assertEqual((user["username"], user["system"]), ("orbit-omega", True))
        key = global_args(self.steps, "Install the orbit-omega key")
        self.assertEqual((key["user"], key["key"]), ("orbit-omega", INPUTS["orbit_omega_public_key"]))

    def test_names_stay_in_orbit_omega(self):
        for name, step in self.steps.items():
            args = step["task"].get("globalArgs", {})
            for field in ("path", "service", "username"):
                if field in args:
                    self.assertIn("orbit-omega", args[field], name)

    def test_checksum_only_when_given(self):
        self.assertEqual(global_args(self.steps, "Download the agent")["checksum"], "")
        steps = evaluate(agent_sha256=SHA)
        self.assertEqual(global_args(steps, "Download the agent")["checksum"], "sha256:" + SHA)

    def test_refuses_root_and_bad_inputs_before_connecting(self):
        # 192.0.2.1 is TEST-NET-1: nothing answers there, so a step that tried to connect would hang or fail.
        cases = ({"ssh_user": "root"}, {"ssh_user": "ubuntu;id"}, {"node": "app.dev"},
                 {"nats_url": "nats://x\nOMEGA_NODE=evil"}, {"agent_sha256": "nope"},
                 {"orbit_omega_public_key": INPUTS["orbit_omega_public_key"] + "\nssh-ed25519 AAAAB evil"})
        for bad in cases:
            with self.subTest(bad=bad):
                inputs = {**INPUTS, "host": "192.0.2.1", **bad}
                result = subprocess.run([SWAMP, "workflow", "run", "node-bootstrap", "--json", "--stdin"], cwd=ROOT,
                                        input=json.dumps(inputs), capture_output=True, text=True, timeout=120,
                                        env=dict(os.environ, SWAMP_NO_UPDATE_CHECK="1", SWAMP_NO_TELEMETRY="1"))
                self.assertNotEqual(result.returncode, 0, result.stdout)
                run = json.loads(result.stdout[result.stdout.rfind("\n{\n") + 1:])
                status = {s["name"]: s["status"] for job in run["jobs"] for s in job["steps"]}
                self.assertIn("failed", (status["Refuse a root connection"], status["Check the inputs"]))
                ran = [n for n, s in status.items() if n not in ("Refuse a root connection", "Check the inputs") and s != "skipped"]
                self.assertEqual(ran, [])

    @unittest.skipUnless(shutil.which("systemd-analyze"), "systemd-analyze missing")
    def test_unit_file_verifies(self):
        unit = global_args(self.steps, "Install and start the agent unit")
        self.assertEqual(unit["service"], "orbit-omega-agent.service")
        self.assertIn("Restart=on-failure", unit["unitFile"])
        self.assertIn("User=root", unit["unitFile"])
        with tempfile.TemporaryDirectory() as tmp:
            env = Path(tmp, "agent.env")
            env.write_text("OMEGA_NODE=x\n")
            text = (unit["unitFile"]
                    .replace("/opt/orbit-omega/bin/orbit-omega-agent", shutil.which("true"))
                    .replace("/etc/orbit-omega/agent.env", str(env)))
            path = Path(tmp, "orbit-omega-agent.service")
            path.write_text(text)
            result = subprocess.run(["systemd-analyze", "verify", "--man=no", str(path)],
                                    capture_output=True, text=True)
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
            config.write_text(f"Include {tmp}/dropin.conf\nHostKey {key}\nPasswordAuthentication yes\nPermitRootLogin yes\n")
            effective = subprocess.run(["/usr/sbin/sshd", "-T", "-f", str(config), "-C", "user=ubuntu,host=h,addr=127.0.0.1"],
                                       capture_output=True, text=True)
            if "privilege separation" in effective.stderr:
                self.skipTest("sshd needs /run/sshd")
            self.assertEqual(effective.returncode, 0, effective.stderr)
            lines = effective.stdout.splitlines()
            for want in ("permitrootlogin no", "passwordauthentication no", "kbdinteractiveauthentication no",
                         "pubkeyauthentication yes"):
                self.assertIn(want, lines)


DOCKER_SETUP = """
set -e
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null && apt-get install -y -qq openssh-server >/dev/null
printf '#!/bin/sh\\necho "$@" >> /tmp/systemctl.log\\n' > /usr/local/bin/systemctl && chmod +x /usr/local/bin/systemctl
mkdir -p /etc/orbit-omega
"""


@unittest.skipUnless(os.environ.get("OMEGA_TEST_DOCKER") == "1" and shutil.which("docker"), "set OMEGA_TEST_DOCKER=1")
class HardenSsh(unittest.TestCase):
    """Runs the Harden SSH command as root in a throwaway Ubuntu container."""

    @classmethod
    def setUpClass(cls):
        steps = evaluate()
        cls.dropin = global_args(steps, "Stage the SSH hardening")["content"]
        cls.command = global_args(steps, "Harden SSH")["command"]

    def run_case(self, prepare):
        script = DOCKER_SETUP + prepare + textwrap.dedent(f"""
            cat > /etc/orbit-omega/sshd-hardening.conf <<'DROPIN'
            {{dropin}}DROPIN
            set +e
            sh -c "$HARDEN"; echo "first=$?"
            sh -c "$HARDEN"; echo "second=$?"
            echo "dropin=$(test -e /etc/ssh/sshd_config.d/01-orbit-omega.conf && echo present || echo absent)"
            echo "reloads=$(grep -c reload /tmp/systemctl.log 2>/dev/null || echo 0)"
        """).replace("{dropin}", self.dropin)
        result = subprocess.run(["docker", "run", "--rm", "-e", "HARDEN", "ubuntu:24.04", "bash", "-c", script],
                                env=dict(os.environ, HARDEN=self.command), capture_output=True, text=True, timeout=600)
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
        out = self.run_case("echo 'PasswordAuthentication yes' > /etc/ssh/sshd_config.d/00-site.conf\n")
        self.assertIn("first=1", out)
        self.assertIn("dropin=absent", out)


if __name__ == "__main__":
    unittest.main()
