"""The production home that instance:clone leaves is the host checkout that the first container deploy adopts."""
import importlib.util
import json
import re
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

import yaml

SWAMP = Path(__file__).resolve().parents[1]
HOME = "/home/orbit-app-2"
EXPRESSION = re.compile(r"\$\{\{\s*inputs\.intent\.([a-z_.]+)\s*\}\}")

spec = importlib.util.spec_from_file_location("clone_first_deploy_phase", SWAMP / "ansible/files/instance-release-phase.py")
phase = importlib.util.module_from_spec(spec)
spec.loader.exec_module(phase)


def git(*args, cwd):
    return subprocess.run(["git", "-c", "user.name=Orbit", "-c", "user.email=orbit@example.test", *args],
                          cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class CloneFirstDeployTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name) / "home"
        initial = self.home / "releases/initial"
        (initial / "public").mkdir(parents=True)
        (initial / "public/index.php").write_text("<?php\n")
        git("init", "-q", cwd=initial)
        git("add", ".", cwd=initial)
        git("commit", "-q", "-m", "initial", cwd=initial)
        self.commit = git("rev-parse", "HEAD", cwd=initial)
        (self.home / ".env").write_text("APP_ENV=production\n")
        self.intent = {"user": "orbit-app-2", "application": str(initial).replace(str(self.home), HOME),
                       "home": {"path": HOME, "environment_link": "../../.env"},
                       "source": {"checkout": HOME + "/releases/initial"}}

    def local(self, value):
        return value.replace(HOME, str(self.home))

    def resolve(self, value):
        def lookup(match):
            found = self.intent
            for key in match[1].split("."):
                found = found[key]
            return found
        resolved = EXPRESSION.sub(lookup, value)
        self.assertNotIn("${{", resolved, value)
        return resolved

    def apply_clone_home_steps(self):
        """Run the clone source's declared idempotent writes that follow its checkout, as its account in the home."""
        workflow = yaml.safe_load((SWAMP / "workflows/workflow-instance-clone-source.yaml").read_text())
        reviewed = json.loads((SWAMP / "tests/writes-reviewed.json").read_text())["steps"]["instance-clone-source"]
        steps = workflow["jobs"][0]["steps"]
        names = [step["name"] for step in steps]
        ran = []
        for step in steps[names.index("source-commit") + 1:]:
            if reviewed.get(step["name"]) != "idempotent":
                continue
            argv = step["task"]["inputs"]["argv"]
            self.assertEqual(argv[:4] + argv[5:9], ["/usr/bin/sudo", "-n", "-H", "-u", "--", "/usr/bin/env", "-C", "${{ inputs.intent.home.path }}"])
            command = [self.local(self.resolve(item)) for item in argv[9:]]
            subprocess.run(command, cwd=self.home, check=True, capture_output=True, text=True)
            ran.append(step["name"])
        return ran

    def as_account(self, args, **kwargs):
        """The release phase's `runuser -u orbit-app-2 --` against the temporary home."""
        args = [self.local(str(item)) for item in args]
        start = args.index("runuser")
        return real_run([*args[:start], *args[start + 4:]], **kwargs)

    def test_the_first_deploy_reads_the_clones_commit_and_preview_root_from_current(self):
        self.assertIn("source-environment-link", self.apply_clone_home_steps())
        legacy = {"project_id": 2, "home": HOME, "commit": self.commit, "units": []}
        with patch.object(phase.subprocess, "run", side_effect=self.as_account):
            # build() refuses unless the adopted checkout is at the admitted commit; reserve() sizes it.
            self.assertEqual(phase.Release.legacy_commit(MagicMock(), legacy), self.commit)
            self.assertGreater(phase.Release.legacy_usage(MagicMock(), legacy, [HOME + "/current/"]), 0)
        self.assertEqual(sorted(path.name for path in self.home.iterdir()), [".env", "current", "releases"])
        # Instance::effectiveRoot() roots the preview Route at <home>/current/<root>.
        self.assertTrue((self.home / "current/public/index.php").is_file())
        self.assertEqual((self.home / "current/.env").resolve(), (self.home / ".env").resolve())

    def test_a_retry_keeps_the_link_and_a_foreign_current_fails_the_step(self):
        self.apply_clone_home_steps()
        self.apply_clone_home_steps()
        self.assertEqual((self.home / "current").resolve(), (self.home / "releases/initial").resolve())
        for foreign in ("link", "directory"):
            with self.subTest(foreign=foreign):
                (self.home / "current").unlink()
                (self.home / "current").symlink_to("releases/other") if foreign == "link" else (self.home / "current").mkdir()
                with self.assertRaises(subprocess.CalledProcessError):
                    self.apply_clone_home_steps()

    def test_the_clone_check_reads_the_commit_that_current_serves(self):
        workflow = yaml.safe_load((SWAMP / "workflows/workflow-instance-clone-check.yaml").read_text())
        commit = next(step for step in workflow["jobs"][0]["steps"] if step["name"] == "commit")
        argv = commit["task"]["inputs"]["argv"]
        self.assertEqual(argv[argv.index("-C") + 1], '${{ inputs.intent.home.path + "/current" }}')


real_run = subprocess.run

if __name__ == "__main__":
    unittest.main()
