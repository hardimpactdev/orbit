"""A production home fresh from instance:clone, `.env` and `releases/initial` only, takes its first container deploy."""
import importlib.util
import json
import re
import subprocess
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import MagicMock, patch

import yaml

SWAMP = Path(__file__).resolve().parents[1]
HOME = "/home/orbit-app-2"
EXPRESSION = re.compile(r"\$\{\{\s*inputs\.intent\.([a-z_.]+)\s*\}\}")
DOMAIN = "webtest.prod.orbit"

spec = importlib.util.spec_from_file_location("clone_first_deploy_phase", SWAMP / "ansible/files/instance-release-phase.py")
phase = importlib.util.module_from_spec(spec)
spec.loader.exec_module(phase)
real_run = subprocess.run


def git(*args, cwd):
    return real_run(["git", "-c", "user.name=Orbit", "-c", "user.email=orbit@example.test", *args],
                    cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class CloneFirstDeployTest(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        root = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        # The home that the clone source leaves: a real Git checkout in releases/initial and the home .env.
        self.home = root / "home"
        initial = self.home / "releases/initial"
        (initial / "public").mkdir(parents=True)
        (initial / "public/index.php").write_text("<?php echo 'secret';\n")
        git("init", "-q", cwd=initial)
        git("add", ".", cwd=initial)
        git("commit", "-q", "-m", "initial", cwd=initial)
        self.commit = git("rev-parse", "HEAD", cwd=initial)
        (self.home / ".env").write_text("APP_ENV=production\n")
        (initial / ".env").symlink_to("../../.env")
        self.intent = {"user": "orbit-app-2", "application": HOME + "/releases/initial",
                       "home": {"path": HOME, "environment_link": "../../.env"},
                       "source": {"checkout": HOME + "/releases/initial"}}
        # The release controller's Node state, as the production-release tests set it up.
        config = root / "host.json"
        config.write_text(json.dumps({"node_id": 25, "pool": "selected"}))
        (root / "orbit_route_withdraw.py").symlink_to(SWAMP / "ansible/module_utils/orbit_route_withdraw.py")
        (root / "orbit-release-container").symlink_to(SWAMP / "scripts/release-container.py")
        self.stack.enter_context(patch.object(phase, "BASE", root / "instances"))
        self.stack.enter_context(patch.object(phase, "LIB", root))
        self.stack.enter_context(patch.object(phase, "CONFIG", config))
        self.candidate = {"status": "200"}
        self.stack.enter_context(patch.object(phase, "run", side_effect=self.host))
        # The Gateway's legacy entry for a fresh clone (ProductionContainerRelease::material).
        self.legacy = {"project_id": 2, "home": HOME, "checkout": HOME + "/releases/initial", "commit": self.commit, "units": []}
        self.plan = {"instance_id": 4, "operation_id": 363, "node_id": 25, "sha": self.commit, "expected_live": None,
                     "action": "deploy", "php_version": "8.5", "routes": [{"id": 9, "domain": DOMAIN, "web_root": "public"}],
                     "shared_paths": ["storage"], "health_path": "/up", "application_suffix": "", "units": [], "steps": [],
                     "legacy": self.legacy}

    def local(self, value):
        return str(value).replace(HOME, str(self.home))

    def host(self, args, *, data=None, check=True, **kwargs):
        """The Node: the account's own commands run for real on the home; Caddy and systemd are stand-ins."""
        args = [str(item) for item in args]
        name = Path(args[0]).name
        if name == "runuser":
            result = real_run([self.local(item) for item in args[4:]], capture_output=True, text=True)
        elif name == "flock":
            result = real_run(args, capture_output=True, text=True, pass_fds=kwargs.get("pass_fds", ()))
        elif name == "orbit-instance-release-routes":
            selected = phase.BASE / "4/selected"
            selected.mkdir(parents=True, exist_ok=True)
            step = args[1]
            if step == "select":
                (selected / "upstream.caddy").unlink(missing_ok=True)
                (selected / "upstream.caddy").symlink_to("../upstream.caddy")
            elif step == "restore":
                (selected / "upstream.caddy").unlink(missing_ok=True)
            elif step == "fence":
                (selected / "00-release-fence.caddy").write_text(json.loads(data)["verify_token"])
            elif step == "unfence":
                (selected / "00-release-fence.caddy").unlink(missing_ok=True)
            result = CompletedProcess(args, 0, "", "")
        elif name == "curl":
            result = CompletedProcess(args, 0, self.answer(args, data), "")
        else:
            result = CompletedProcess(args, 0, "", "")
        if check and result.returncode:
            raise phase.Refusal(f"deployment.step_failed: {name} exited {result.returncode}")
        return result

    def answer(self, args, data):
        """Caddy on the Node: the candidate behind the selected upstream, else the preview site's root."""
        url = args[-1]
        retries = " 0" if "%{num_retries}" in " ".join(args) else ""
        if url.startswith("http://10.0.0.8:8080"):
            return self.candidate["status"] + retries
        selected = phase.BASE / "4/selected"
        fence = selected / "00-release-fence.caddy"
        if fence.exists() and data != "X-Orbit-Release-Verify: " + fence.read_text() + "\n":
            return "503" + retries
        if (selected / "upstream.caddy").is_symlink():
            return "200" + retries
        # Instance::effectiveRoot() roots the preview at <home>/current/public. A missing root answers 404.
        return ("200" if Path(self.local(HOME + "/current/public")).is_dir() else "404") + retries

    def release(self, operation=363):
        release = phase.Release(4, self.commit, operation)
        release.root.mkdir(parents=True, exist_ok=True)
        release.private.mkdir(mode=0o700, exist_ok=True)
        (release.root / "upstream.caddy").write_text("")
        release.inventory = phase.read(release.private / "inventory.json", {"live": None, "old": None})
        release.state = {}
        release.ctl = {**release.ctl, "instance": MagicMock(return_value=None), "memory_use": MagicMock(return_value=(0, 0, 0)),
                       "capacity_estimate": MagicMock(return_value={"available_bytes": {"ram": 8, "swap": 8, "pool": 8 * 1024**3},
                                                                    "required_bytes": {"ram": 1, "swap": 0, "pool": 1}})}
        # Container work: preparation, the guest build, readiness and unit handover are stand-ins.
        for method in ("primitive", "sql", "converge_checkout", "prepare_vp", "write_service", "steps", "identity",
                       "stop_work", "restore_work", "check_legacy_quiet", "enable_candidate", "incus"):
            self.stack.enter_context(patch.object(release, method, return_value=None))
        self.stack.enter_context(patch.object(release, "install_units", return_value=[]))
        self.stack.enter_context(patch.object(release, "capture_work", return_value=[]))
        self.stack.enter_context(patch.object(release, "guest_action", return_value="sha256:" + "a" * 64))
        self.stack.enter_context(patch.object(release, "user", return_value=CompletedProcess([], 0, "100\ttotal\n", "")))
        return release

    def build_and_ready(self, release):
        release.build(self.plan)
        self.assertTrue(release.state["built"])
        # Clone and readiness run in the candidate container: their outcome stands in here.
        release.persist(ready=True, address="10.0.0.8")

    def test_the_first_deploy_adopts_releases_initial_and_selects_the_clones_commit(self):
        release = self.release()
        self.build_and_ready(release)
        release.switch()
        self.assertTrue(release.state["migration_committed"])
        self.assertEqual(phase.os.readlink(release.root / "live"), release.container(self.commit))
        release.check_selection(self.commit)
        self.assertEqual(self.answer(["curl", "https://" + DOMAIN + "/up"], None), "200")

    def test_a_failed_first_cutover_restores_the_preview_and_leaves_the_next_deploy_possible(self):
        self.candidate["status"] = "502"
        release = self.release()
        self.build_and_ready(release)
        with self.assertRaisesRegex(phase.Refusal, "restored the previous selection"):
            release.switch()
        self.assertTrue(release.state["reversed"])
        self.assertEqual(release.state["initial_statuses"], ["404"])
        self.assertFalse((release.root / "live").exists())
        self.assertFalse((phase.BASE / "4/selected/00-release-fence.caddy").exists())
        self.assertFalse((phase.BASE / "legacy-schedules/2/adopted").exists())
        self.assertEqual(self.answer(["curl", "https://" + DOMAIN + "/up"], None), "404")
        # A retry builds again from the same untouched checkout.
        self.candidate["status"] = "200"
        retry = self.release(367)
        self.plan["operation_id"] = 367
        self.build_and_ready(retry)
        retry.switch()
        self.assertEqual(phase.os.readlink(retry.root / "live"), retry.container(self.commit))

    def test_a_host_checkout_that_served_must_answer_200_again_after_switch_back(self):
        release = self.release()
        release.state = {"routes": self.plan["routes"], "health_path": "/up", "initial_statuses": ["200"]}
        with self.assertRaisesRegex(phase.Refusal, "health check failed"):
            release.legacy_restored()

    def resolve(self, value):
        def lookup(match):
            found = self.intent
            for key in match[1].split("."):
                found = found[key]
            return found
        resolved = EXPRESSION.sub(lookup, value)
        self.assertNotIn("${{", resolved, value)
        return resolved

    def test_the_clone_leaves_no_preview_root_so_an_undeployed_preview_serves_no_file(self):
        """Run the clone source's idempotent home writes after its checkout, as its account in the home."""
        workflow = yaml.safe_load((SWAMP / "workflows/workflow-instance-clone-source.yaml").read_text())
        reviewed = json.loads((SWAMP / "tests/writes-reviewed.json").read_text())["steps"]["instance-clone-source"]
        steps = workflow["jobs"][0]["steps"]
        names = [step["name"] for step in steps]
        (self.home / "releases/initial/.env").unlink()
        ran = []
        for step in steps[names.index("source-commit") + 1:]:
            if reviewed.get(step["name"]) != "idempotent":
                continue
            argv = step["task"]["inputs"]["argv"]
            self.assertEqual(argv[:4] + argv[5:9], ["/usr/bin/sudo", "-n", "-H", "-u", "--", "/usr/bin/env", "-C", "${{ inputs.intent.home.path }}"])
            real_run([self.local(self.resolve(item)) for item in argv[9:]], cwd=self.home, check=True, capture_output=True, text=True)
            ran.append(step["name"])
        self.assertEqual(ran, ["source-environment-link"])
        self.assertEqual(sorted(path.name for path in self.home.iterdir()), [".env", "releases"])
        self.assertEqual(self.answer(["curl", "https://" + DOMAIN + "/index.php"], None), "404")


if __name__ == "__main__":
    unittest.main()
