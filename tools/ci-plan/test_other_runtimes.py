"""Tests for other_runtimes.py. Those that read the real Cargo graphs run with ORBIT_TEST_RELEASE_GRAPH=1."""

import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import apple_signing_plan
import other_runtimes as other
import release_selection as rs

ROOT = Path(__file__).resolve().parents[2]
CONN_SERVER = "conn/apps/server/crates/conn-server/src/console/mod.rs"
HUB = "crates/hub/src/hub_release/automation.rs"
AGENT = "crates/agent/src/executor/mod.rs"
DOCS = "docs/flows/hub/release-deploy.mmd"


class OtherRuntimeTests(unittest.TestCase):
    def found(self, artifacts, uncertainties=(), chromium=False):
        answer = {"artifacts": dict.fromkeys(artifacts, ["why"]), "uncertainties": list(uncertainties)}
        with (patch.object(rs, "select", return_value=answer),
              patch.object(apple_signing_plan, "chromium_pin_changed", return_value=chromium),
              contextlib.redirect_stderr(io.StringIO())):
            return other.other_runtimes(ROOT, ["a"], base="HEAD")

    def test_only_runtimes_the_hub_does_not_deploy_count(self):
        self.assertEqual(self.found([]), [])
        # All three Agent platforms follow the Agent.
        hub_deploys = [rs.HUB, rs.AGENT_LINUX, rs.AGENT_LINUX_AARCH64, rs.AGENT_DARWIN, rs.DNS_LINUX, rs.BUS_LINUX]
        self.assertEqual(self.found(hub_deploys), [])
        for artifact in set(rs.COMPONENTS) - set(hub_deploys):
            with self.subTest(artifact):
                self.assertEqual(self.found([artifact]), [artifact])
                self.assertEqual(self.found([rs.HUB, artifact]), [artifact])
        self.assertEqual(self.found([], chromium=True), [other.CHROMIUM])
        self.assertEqual(self.found([rs.HUB], ["foo: unknown path"]), [other.UNCERTAIN])

    def repository(self, commits):
        """A repository with one commit per dict of files, each on the last. Returns its folder and the SHAs."""
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name).resolve()

        def git(*args):
            return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.test", *args], cwd=root,
                                  check=True, capture_output=True, text=True).stdout.strip()
        git("init", "-q")
        shas = []
        for files in commits:
            for name, text in files.items():
                (root / name).write_text(text)
            git("add", "-A")
            git("commit", "-q", "--allow-empty", "-m", "c")
            shas.append(git("rev-parse", "HEAD"))
        self.git = git
        return root, shas

    def entries(self, root, base, releases=(), broken=()):
        """Each file stands for the runtime it is named after. The planners must see a commit's own tree."""
        def planned(checkout, paths, parent):
            tree = {path.name: path.read_text() for path in checkout.iterdir()
                    if path.is_file() and path.name != ".git"}
            self.seen.append((sorted(paths), parent, tree))
            if set(paths) & set(broken):
                raise ValueError("no plan")
            return [path for path in sorted(paths) if path.startswith("orbit-")]

        def other_than_orbit(checkout, paths, *, base):
            return [path for path in paths if not path.startswith(("orbit-", "docs"))]
        self.seen = []
        with (patch.object(other.plan, "releases_only", side_effect=planned),
              patch.object(other, "other_runtimes", side_effect=other_than_orbit),
              contextlib.redirect_stderr(io.StringIO())):
            return other.push_commits(root, base, list(releases))

    def test_every_commit_of_a_batch_answers_for_itself_alone(self):
        root, [base, docs, conn, hub] = self.repository([
            {"docs": "0"}, {"docs": "1"}, {"conn-server": "1"}, {"orbit-hub": "1", "docs": "2"}])

        def commit(sha, releases=(), others=()):
            return {"sha": sha, "releases": list(releases), "other_runtimes": list(others)}
        self.assertEqual(self.entries(root, base, ["orbit-hub"]),
                         [commit(docs), commit(conn, (), ["conn-server"]), commit(hub, ["orbit-hub"])])
        self.assertEqual(self.seen, [
            (["docs"], base, {"docs": "1"}),
            (["conn-server"], docs, {"docs": "1", "conn-server": "1"}),
            (["docs", "orbit-hub"], conn, {"docs": "2", "conn-server": "1", "orbit-hub": "1"}),
        ])
        self.assertEqual(len(self.git("worktree", "list").splitlines()), 1, "a checkout was left behind")
        # A push of one commit is planned in the run's own checkout.
        self.assertEqual(self.entries(root, conn), [commit(hub, ["orbit-hub"])])
        # A build only the whole push selects is still needed by someone.
        self.assertEqual(self.entries(root, base, ["orbit-agent"])[-1]["releases"], ["orbit-hub", "orbit-agent"])
        # A commit whose plan fails needs everything, and only it does.
        self.assertEqual(self.entries(root, base, broken=["conn-server"]),
                         [commit(docs), other.needs_everything(conn), commit(hub, ["orbit-hub"])])

    def test_a_push_without_a_readable_history_needs_everything(self):
        root, shas = self.repository([{"docs": str(n)} for n in range(11)])
        everything = {"releases": list(other.plan.BINARIES), "other_runtimes": [other.UNCERTAIN]}
        for base in ("0" * 40, "f" * 40, shas[-1]):
            self.assertEqual(self.entries(root, base), [{"sha": shas[-1], **everything}])
        self.assertEqual(self.entries(root, shas[0]), [{"sha": sha, **everything} for sha in shas[1:]])
        self.assertEqual(self.seen, [])

    def test_a_failed_selection_is_uncertain_and_the_output_is_one_line(self):
        root, [base, head] = self.repository([{"docs": "0"}, {"docs": "1"}])
        out = io.StringIO()
        with (patch.object(other.plan, "releases_only", return_value=["orbit-hub"]),
              patch.object(rs, "select", side_effect=KeyError("x")), patch.dict(os.environ, CHANGED_RELEASES="[]"),
              contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()),
              contextlib.chdir(root)):
            self.assertEqual(other.main([base]), 0)
        name, _, value = out.getvalue().strip().partition("=")
        self.assertEqual(name, "push_commits")
        self.assertEqual(json.loads(value), [
            {"sha": head, "releases": ["orbit-hub"], "other_runtimes": [other.UNCERTAIN]}])

    @unittest.skipUnless(os.environ.get("ORBIT_TEST_RELEASE_GRAPH") == "1",
                         "reads the real Cargo graphs; set ORBIT_TEST_RELEASE_GRAPH=1")
    def test_real_changes(self):
        servers = [rs.CONN_SERVER_LINUX, rs.CONN_SERVER_DARWIN]
        for paths, expected in [
            ([DOCS, "README.md", "conn/docs/index.md"], []),
            (["crates/hub/src/hub_release/automation/fleet/tests.rs", "conn/apps/ios/ConnTests/a.swift",
              "conn/apps/server/crates/conn-server/tests/retired_peer_pairing.rs"], []),
            ([HUB], []),
            ([AGENT], []),
            ([CONN_SERVER], servers),
            ([HUB, CONN_SERVER], servers),
            (["conn/apps/ios/Conn/a.swift"], [rs.CONN_IOS]),
            (["apps/macos/a.swift", HUB], [rs.ORBIT_MACOS]),
            (["unplaced/a.bin"], [other.UNCERTAIN]),
        ]:
            with self.subTest(paths=paths), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(sorted(other.other_runtimes(ROOT, paths, base="HEAD")), sorted(expected))


if __name__ == "__main__":
    unittest.main()
