"""Offline publication races for the main deployment gate."""

from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import call, patch

import main_deploy_ready as gate


HEAD, PARENT, OLD = CHAIN = ["bd01a9e4", "6c4f1016", "91abb4f2"]
GATEWAY, AGENT = gate.BINARIES


def pair(binary, sha):
    name = f"{binary}-{sha}-linux-x86_64"
    if binary == AGENT:
        name += ".tar.gz"
    return [{"name": name + ext, "state": "uploaded", "size": 42} for ext in ("", ".sha256")]


OLD_PAIRS = pair(GATEWAY, OLD) + pair(AGENT, OLD)


class PlannerTests(unittest.TestCase):
    def test_candidate_planner_ignores_dns_only_changes(self):
        real_run = subprocess.run

        def run(command, **kwargs):
            if command[:2] == ["git", "cat-file"]:
                return subprocess.CompletedProcess(command, 1)  # Older standalone planner.
            if command[:2] == ["git", "show"]:
                self.assertEqual(command[2], f"{OLD}:tools/ci-plan/plan.py")
                return subprocess.CompletedProcess(command, 0, stdout=planner)
            return real_run(command, **kwargs)

        self.addCleanup(gate.releases.cache_clear)
        with patch.object(subprocess, "run", side_effect=run):
            for package, expected in [(GATEWAY, [GATEWAY]), ("orbit-dns", [])]:
                with self.subTest(package=package):
                    gate.releases.cache_clear()
                    planner = (f"import sys; assert sys.argv[1] == '{OLD}'; "
                               f"""print('releases=["{package}"]')""").encode()
                    self.assertEqual(gate.releases(OLD), expected)
                    if package == "orbit-dns":
                        self.assertEqual(gate.missing_pairs(CHAIN, OLD_PAIRS), {})


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.api = self.enterContext(patch.object(gate.github, "api", return_value={"id": 42}))
        self.assets = self.enterContext(patch.object(gate.github, "assets"))
        self.pages = self.enterContext(patch.object(gate.github, "pages", return_value=[]))
        self.sleep = self.enterContext(patch.object(gate.time, "sleep"))
        self.plan = self.enterContext(patch.object(gate, "releases", side_effect=lambda sha:
                                                    [GATEWAY] if sha == OLD else []))

    def test_disabled_publishing_skips_before_git_or_github(self):
        with tempfile.TemporaryDirectory() as folder:
            config = Path(folder, "publishing.json")
            config.write_text('{"builds-main": false, "static-php": false, "core-yaml-nightly": false}')
            with patch.object(gate.publishing, "FILE", config), patch.object(subprocess, "check_output") as git:
                gate.main()
        git.assert_not_called()
        self.api.assert_not_called()

    def test_transient_server_error_during_poll(self):
        self.pages.return_value = [{"workflow_runs": [{"head_sha": PARENT}]}]
        error = subprocess.CalledProcessError(1, "gh", stderr="gh: Bad Gateway (HTTP 502)")
        self.assets.side_effect = [OLD_PAIRS, error, OLD_PAIRS + pair(GATEWAY, PARENT)]
        gate.wait_for_builds(CHAIN)
        self.assertEqual(self.sleep.call_args_list, [call(15), call(5)])

    def test_parent_upload_in_two_parts(self):
        gateway = pair(GATEWAY, PARENT)
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + gateway[:1], OLD_PAIRS + gateway]
        run = {"workflow_runs": [{"head_sha": PARENT}]}
        self.pages.side_effect = [[{"workflow_runs": []}, run], [], [], [run]]
        gate.wait_for_builds(CHAIN)
        self.assertEqual(self.sleep.call_args_list, [call(15), call(15)])
        for status, query in zip(("queued", "in_progress"), self.pages.call_args_list):
            self.assertIn(f"ci.yml/runs?branch=main&event=push&status={status}&", query.args[0])

    def test_new_build_and_unchanged_ancestor(self):
        self.assets.return_value = pair(GATEWAY, HEAD) + pair(AGENT, OLD)
        gate.wait_for_builds(CHAIN)
        self.plan.assert_called_once_with(OLD)
        self.pages.assert_not_called()

    def test_failed_parent_and_unrelated_runs(self):
        self.assets.return_value = OLD_PAIRS
        self.pages.return_value = [{"workflow_runs": [{"head_sha": s} for s in (HEAD, OLD, "side")]}]
        with self.assertRaisesRegex(SystemExit, f"orbit-gateway.*{PARENT}.*{OLD}"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_completion_between_api_calls(self):
        self.assets.side_effect = [OLD_PAIRS, OLD_PAIRS + pair(GATEWAY, PARENT)]
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_first_publication(self):
        self.api.side_effect = [subprocess.CalledProcessError(1, "gh", stderr="(HTTP 404)"), {"id": 42}]
        self.pages.return_value = [{"workflow_runs": [{"head_sha": PARENT}]}]
        self.assets.return_value = pair(GATEWAY, PARENT) + pair(AGENT, PARENT)
        gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(15)

    def test_timeout(self):
        self.assets.return_value = OLD_PAIRS
        self.pages.return_value = [{"workflow_runs": [{"head_sha": PARENT}]}]
        with patch.object(gate.time, "monotonic", side_effect=[0, 899, 900]):
            with self.assertRaisesRegex(SystemExit, "timed out.*orbit-gateway"):
                gate.wait_for_builds(CHAIN)
        self.sleep.assert_called_once_with(1)

    def test_invalid_or_absent_agent(self):
        for index, key, value in [(0, "size", 0), (0, "size", 2**28 + 1), (1, "size", 513),
                                  (1, "state", "starter"), (0, "name", "darwin")]:
            with self.subTest(value=value):
                agent = pair(AGENT, PARENT)
                agent[index][key] = value
                self.assets.return_value = pair(GATEWAY, HEAD) + agent
                with self.assertRaisesRegex(SystemExit, f"orbit-agent.*{PARENT}"):
                    gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()

    def test_revert_does_not_skip_newest_complete_pair(self):
        self.plan.side_effect = lambda sha: [AGENT] if sha == PARENT else []
        self.assets.return_value = OLD_PAIRS + pair(AGENT, PARENT)
        with self.assertRaisesRegex(SystemExit, f"orbit-agent.*incompatible pair at {PARENT}"):
            gate.wait_for_builds(CHAIN)
        self.sleep.assert_not_called()
