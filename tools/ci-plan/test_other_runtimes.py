"""Tests for other_runtimes.py. Those that read the real Cargo graphs run with ORBIT_TEST_RELEASE_GRAPH=1."""

import contextlib
import io
import os
from pathlib import Path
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
        # Both of the Agent's platforms follow the Agent.
        hub_deploys = [rs.HUB, rs.AGENT_LINUX, rs.AGENT_DARWIN, rs.DNS_LINUX]
        self.assertEqual(self.found(hub_deploys), [])
        for artifact in set(rs.COMPONENTS) - set(hub_deploys):
            with self.subTest(artifact):
                self.assertEqual(self.found([artifact]), [artifact])
                self.assertEqual(self.found([rs.HUB, artifact]), [artifact])
        self.assertEqual(self.found([], chromium=True), [other.CHROMIUM])
        self.assertEqual(self.found([rs.HUB], ["foo: unknown path"]), [other.UNCERTAIN])

    def test_a_selection_that_fails_is_uncertain_and_never_fails_the_plan(self):
        for error in (ValueError("not a commit"), OSError("no cargo"), KeyError("x")):
            out = io.StringIO()
            with (patch.object(other.plan, "changed_paths", side_effect=error), contextlib.redirect_stdout(out),
                  contextlib.redirect_stderr(io.StringIO())):
                self.assertEqual(other.main(["a" * 40]), 0)
            self.assertEqual(out.getvalue(), 'other_runtimes=["uncertain"]\n')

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
