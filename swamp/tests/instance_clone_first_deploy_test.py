"""A production home fresh from instance:clone, `.env` and `releases/initial` only, takes its first container deploy."""
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import tempfile
import textwrap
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
RENDERER = SWAMP.parent / "apps/gateway/app/Infrastructure/AppDev/DevelopmentCaddyConfigRenderer.php"
FRANKENPHP = shutil.which("frankenphp") or "/opt/orbit-runtime/current/php/8.5/bin/frankenphp"


def adapted_undeployed_response():
    """The undeployed clone's response as Caddy adapts the renderer's own directive: (status, body), or None without the adapter."""
    if not os.access(FRANKENPHP, os.X_OK):
        return None
    source = RENDERER.read_text()
    directive = re.search(r"UndeployedResponse = <<<'CADDY'\n(.*?)\n\s*CADDY;", source, re.DOTALL)
    if directive is None:
        raise AssertionError("DevelopmentCaddyConfigRenderer has no UndeployedResponse nowdoc")
    with tempfile.TemporaryDirectory() as directory:
        config = Path(directory) / "Caddyfile"
        config.write_text("http://webtest.prod.orbit {\n" + textwrap.dedent(directive[1]) + "\n}\n")
        adapted = json.loads(real_run([FRANKENPHP, "adapt", "--config", str(config), "--adapter", "caddyfile"],
                                      check=True, capture_output=True, text=True).stdout)
    handlers = [handler for server in adapted["apps"]["http"]["servers"].values() for route in server["routes"]
                for subroute in route["handle"] for inner in subroute.get("routes", [subroute]) for handler in inner.get("handle", [inner])]
    response = next(handler for handler in handlers if handler["handler"] == "static_response")
    return str(response["status_code"]), response["body"]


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
        self.preview = None
        self.account = []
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
            self.account.append(args[4:])
            result = real_run([self.local(item) for item in args[4:]], capture_output=True, text=True)
            result = CompletedProcess(result.args, result.returncode, result.stdout.replace(str(self.home), HOME), result.stderr)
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
        """Caddy on the Node: the candidate behind the selected upstream, else the Instance's own site."""
        url = args[-1]
        written = args[args.index("-w") + 1] if "-w" in args else "%{http_code}"
        body = ""
        selected = phase.BASE / "4/selected"
        fence = selected / "00-release-fence.caddy"
        if url.startswith("http://10.0.0.8:8080"):
            status = self.candidate["status"]
        elif fence.exists() and data != "X-Orbit-Release-Verify: " + fence.read_text() + "\n":
            status = "503"
        elif (selected / "upstream.caddy").is_symlink():
            status = "200"
        else:
            if self.preview is None:
                raise AssertionError("this case needs the adapted undeployed response: call self.undeployed_preview()")
            # A site renders the response it was published with: an undeployed clone's is fixed
            # (DevelopmentCaddyConfigRenderer), a serving host's comes from its PHP.
            status, body = self.preview.pop(0) if len(self.preview) > 1 else self.preview[0]
        return written.replace("%{http_code}", status).replace("%{num_retries}", "0") if not written.startswith("\n") else body + "\n" + status

    def undeployed_preview(self):
        adapted = adapted_undeployed_response()
        if adapted is None:
            self.skipTest(f"SKIPPED LOUDLY: needs FrankenPHP's Caddy adapter at {FRANKENPHP} to adapt the undeployed preview response")
        self.preview = [adapted]
        return adapted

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
        for method in ("primitive", "sql", "park", "converge_checkout", "prepare_vp", "write_service", "steps", "identity",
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
        self.undeployed_preview()
        release = self.release()
        self.build_and_ready(release)
        self.assertTrue(release.state["legacy"]["undeployed"])
        release.switch()
        self.assertTrue(release.state["migration_committed"])
        self.assertEqual(phase.os.readlink(release.root / "live"), release.container(self.commit))
        release.check_selection(self.commit)
        self.assertEqual(self.answer(["curl", "https://" + DOMAIN + "/up"], None), "200")

    def test_a_failed_first_cutover_restores_the_unavailable_preview_and_leaves_the_next_deploy_possible(self):
        self.undeployed_preview()
        self.candidate["status"] = "502"
        release = self.release()
        self.build_and_ready(release)
        with self.assertRaisesRegex(phase.Refusal, "restored the previous selection"):
            release.switch()
        self.assertTrue(release.state["reversed"])
        self.assertFalse((release.root / "live").exists())
        self.assertFalse((phase.BASE / "4/selected/00-release-fence.caddy").exists())
        self.assertFalse((phase.BASE / "legacy-schedules/2/adopted").exists())
        release.execute("release-unused")
        self.assertTrue(release.execute("readback")["legacy_restored"])
        self.candidate["status"] = "200"
        retry = self.release(367)
        self.plan["operation_id"] = 367
        # The next deploy's build goes through the dispatcher that refuses when another release owns the Instance.
        with patch.object(phase.sys, "stdin", io.StringIO(json.dumps(self.plan))):
            retry.execute("build")
        retry.persist(ready=True, address="10.0.0.8")
        retry.switch()
        self.assertEqual(phase.os.readlink(retry.root / "live"), retry.container(self.commit))

    def test_an_undeployed_preview_that_answers_an_error_is_not_restored(self):
        for answer in [("502", ""), ("503", "")]:
            with self.subTest(answer=answer):
                release = self.release()
                release.state = {"routes": self.plan["routes"], "health_path": "/up", "legacy": {**self.legacy, "undeployed": True}}
                self.preview = [answer]
                with self.assertRaisesRegex(phase.Refusal, "unavailable response"):
                    release.legacy_restored()

    def serve_from_current(self, commit_of_current=None):
        """A host checkout that served: current selects a release, as the retired host deploy left it."""
        target = "releases/initial"
        if commit_of_current:
            other = self.home / "releases/other"
            real_run(["cp", "-a", str(self.home / "releases/initial"), str(other)], check=True)
            (other / "public/index.php").write_text("<?php echo 'b';\n")
            git("commit", "-q", "-am", "b", cwd=other)
            target = "releases/other"
        (self.home / "current").symlink_to(target)
        return git("rev-parse", "HEAD", cwd=self.home / "current")

    def test_a_serving_host_takes_its_commit_from_current_not_from_the_record(self):
        served = self.serve_from_current(commit_of_current=True)
        self.assertNotEqual(served, self.commit)
        release = self.release()
        with self.assertRaisesRegex(phase.Refusal, "physical legacy checkout differs"):
            release.build(self.plan)
        self.assertFalse(release.state.get("built"))

    def test_a_serving_host_502_before_and_after_never_counts_as_restored(self):
        self.serve_from_current()
        self.preview = [("502", "")]
        release = self.release()
        release.state = {"routes": self.plan["routes"], "health_path": "/up", "legacy": {**self.legacy, "undeployed": False}}
        with self.assertRaisesRegex(phase.Refusal, "health check failed"):
            release.legacy_restored()

    def test_a_serving_host_with_a_transient_502_recovers_once_it_answers_200(self):
        self.serve_from_current()
        self.preview = [("502", "")]
        self.candidate["status"] = "502"
        release = self.release()
        self.build_and_ready(release)
        # The host answers 502 before the cutover and 200 from the fence on.
        self.assertEqual(self.answer(["curl", "https://" + DOMAIN + "/up"], None), "502")
        fence = release.fence
        def recovering(enabled):
            self.preview = [("200", "")]
            fence(enabled)
        self.stack.enter_context(patch.object(release, "fence", side_effect=recovering))
        self.assertFalse(release.state["legacy"]["undeployed"])
        with self.assertRaisesRegex(phase.Refusal, "restored the previous selection"):
            release.switch()
        self.assertFalse((phase.BASE / "legacy-schedules/2/adopted").exists())
        release.execute("release-unused")
        self.assertTrue(release.execute("readback")["legacy_restored"])

    def test_a_release_directory_that_links_outside_the_home_is_refused_before_git_or_du_read_it(self):
        outside = self.home.parent / "outside"
        (self.home / "releases/initial").rename(outside)
        (self.home / "releases/initial").symlink_to(outside)
        release = self.release()
        with self.assertRaisesRegex(phase.Refusal, "not a directory inside the home's releases"):
            release.build(self.plan)
        self.assertEqual([argv[0] for argv in self.account if argv[0] in ("git", "du")], [])
        # A parent component that links outside is refused the same way.
        (self.home / "releases/initial").unlink()
        (self.home / "releases").rename(self.home.parent / "releases-outside")
        (self.home / "releases").symlink_to(self.home.parent / "releases-outside")
        (self.home.parent / "releases-outside/initial").symlink_to(outside)
        with self.assertRaisesRegex(phase.Refusal, "not a directory inside the home's releases"):
            self.release(364).build({**self.plan, "operation_id": 364})

    def test_a_preparation_failure_still_proves_the_clone_is_undeployed(self):
        self.undeployed_preview()
        release = self.release()
        with patch.object(release, "converge_checkout", side_effect=phase.Refusal("deployment.step_failed: prepare")), \
                self.assertRaisesRegex(phase.Refusal, "prepare"):
            release.build(self.plan)
        release.execute("release-unused")
        receipt = release.execute("readback")
        self.assertEqual((receipt["legacy_restored"], receipt["legacy_commit"]), (True, self.commit))
        self.assertFalse((phase.BASE / "4/selected/00-release-fence.caddy").exists())
        self.assertFalse((phase.BASE / "legacy-schedules/2/adopted").exists())

    def resolve(self, value):
        def lookup(match):
            found = self.intent
            for key in match[1].split("."):
                found = found[key]
            return found
        resolved = EXPRESSION.sub(lookup, value)
        self.assertNotIn("${{", resolved, value)
        return resolved

    def test_the_clone_leaves_no_current_so_its_first_deploy_finds_an_undeployed_clone(self):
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


if __name__ == "__main__":
    unittest.main()
