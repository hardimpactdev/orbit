"""Tests for tools/ci-plan/apple_signing_plan.py: target selection, event/ref/repo guards,
and Hub correlation contract constants."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import unittest
from unittest import mock

import apple_signing_plan as asp
import release_selection as rs

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
real_graph = unittest.skipUnless(
    os.environ.get("ORBIT_TEST_RELEASE_GRAPH") == "1",
    "reads the real Cargo graphs; set ORBIT_TEST_RELEASE_GRAPH=1",
)


class EligibilityTests(unittest.TestCase):
    def test_only_canonical_main_push_with_real_base_is_eligible(self):
        sha = "a" * 40
        self.assertTrue(
            asp.is_eligible_main_push(
                event="push",
                ref="refs/heads/main",
                repository="hardimpactdev/orbit",
                base=sha,
            )
        )
        negatives = [
            ("pull_request", "refs/heads/main", "hardimpactdev/orbit", sha),
            ("pull_request_target", "refs/heads/main", "hardimpactdev/orbit", sha),
            ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1", "hardimpactdev/orbit", sha),
            ("workflow_dispatch", "refs/heads/main", "hardimpactdev/orbit", sha),
            ("schedule", "refs/heads/main", "hardimpactdev/orbit", sha),
            ("push", "refs/heads/feature", "hardimpactdev/orbit", sha),
            ("push", "refs/tags/conn-server-v0.7.7", "hardimpactdev/orbit", sha),
            ("push", "refs/heads/main", "fork/orbit", sha),
            ("push", "refs/heads/main", "", sha),
            ("push", "refs/heads/main", "hardimpactdev/orbit", ""),
            ("push", "refs/heads/main", "hardimpactdev/orbit", None),
            ("push", "refs/heads/main", "hardimpactdev/orbit", "0" * 40),
        ]
        for event, ref, repo, base in negatives:
            with self.subTest(event=event, ref=ref, repo=repo, base=base):
                self.assertFalse(
                    asp.is_eligible_main_push(event=event, ref=ref, repository=repo, base=base)
                )


class SelectionTests(unittest.TestCase):
    def _mock_select(self, artifacts, current_releases=(), uncertainties=()):
        return {
            "artifacts": {a: ["reason"] for a in artifacts},
            "current_releases": list(current_releases),
            "uncertainties": list(uncertainties),
        }

    def test_selects_only_affected_mac_targets(self):
        cases = [
            (
                "station only",
                [rs.STATION_LINUX, rs.STATION_DARWIN],
                [],
                {"apple_sign_station": True, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
            (
                "technician with current_releases",
                [rs.TECHNICIAN_LINUX, rs.TECHNICIAN_DARWIN],
                [rs.TECHNICIAN_LINUX, rs.TECHNICIAN_DARWIN],
                {"apple_sign_station": False, "apple_sign_technician": True, "apple_sign_commander": False},
            ),
            (
                "technician without current_releases (workflow-only edit where release-agent-darwin skips)",
                [rs.TECHNICIAN_DARWIN],
                [],
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
            (
                "commander only",
                [rs.COMMANDER_MACOS],
                [],
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": True},
            ),
            (
                "Conn.icns affects station and commander only",
                [rs.STATION_DARWIN, rs.COMMANDER_MACOS],
                [],
                {"apple_sign_station": True, "apple_sign_technician": False, "apple_sign_commander": True},
            ),
            (
                "hub only affects no Mac target",
                [rs.HUB],
                [rs.HUB],
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
            (
                "iOS only affects no Mac signing target",
                [rs.COMMANDER_IOS],
                [],
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
            (
                "docs or tests only",
                [],
                [],
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
        ]
        for label, artifacts, current_releases, expected in cases:
            with self.subTest(label):
                with mock.patch.object(
                    rs, "select", return_value=self._mock_select(artifacts, current_releases)
                ):
                    selected, uncertainties = asp.select_targets(ROOT, ["some/path.rs"], base="a" * 40)
                self.assertEqual(selected, expected)
                self.assertEqual(uncertainties, [])

    def test_empty_paths_returns_all_false_without_calling_selector(self):
        with mock.patch.object(rs, "select", side_effect=AssertionError("must not call select")):
            selected, uncertainties = asp.select_targets(ROOT, [])
        self.assertEqual(selected, asp.empty_outputs())
        self.assertEqual(uncertainties, [])

    def test_unrelated_uncertainties_do_not_fabricate_signing_or_fail_cli(self):
        mock_answer = self._mock_select(
            [],
            [],
            ["apps/macos/Sources/OrbitCore/Models.swift: Orbit.app (apps/macos) has no release job"],
        )
        with mock.patch.object(rs, "select", return_value=mock_answer):
            selected, uncertainties = asp.select_targets(ROOT, ["apps/macos/Sources/OrbitCore/Models.swift"])
        self.assertEqual(selected, asp.empty_outputs())
        self.assertEqual(len(uncertainties), 1)

    def test_cli_fails_closed_for_non_main_or_non_canonical_events(self):
        for extra_args in (
            ["--event", "pull_request", "--ref", "refs/heads/main", "--repository", "hardimpactdev/orbit", "a" * 40],
            ["--event", "merge_group", "--ref", "refs/heads/gh-readonly-queue/main/pr-1", "--repository", "hardimpactdev/orbit", "a" * 40],
            ["--event", "workflow_dispatch", "--ref", "refs/heads/main", "--repository", "hardimpactdev/orbit", "a" * 40],
            ["--event", "push", "--ref", "refs/tags/conn-server-v0.7.7", "--repository", "hardimpactdev/orbit", "a" * 40],
            ["--event", "push", "--ref", "refs/heads/main", "--repository", "other/orbit", "a" * 40],
            ["--event", "push", "--ref", "refs/heads/main", "--repository", "hardimpactdev/orbit", "0" * 40],
            ["--event", "pull_request", "--paths", "conn/apps/server/crates/conn-server/src/main.rs"],
        ):
            with self.subTest(args=extra_args):
                proc = subprocess.run(
                    [sys.executable, str(HERE / "apple_signing_plan.py"), *extra_args],
                    cwd=ROOT,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                parsed = dict(line.split("=", 1) for line in proc.stdout.strip().splitlines())
                self.assertEqual(
                    parsed,
                    {
                        "apple_sign_station": "false",
                        "apple_sign_technician": "false",
                        "apple_sign_commander": "false",
                    },
                )

    def test_contract_constants_and_verified_artifact_names(self):
        self.assertEqual(
            asp.verified_artifact_name(rs.STATION_DARWIN, 12345, 2),
            "apple-signing-verified-station-darwin-arm64-12345-2",
        )
        self.assertEqual(
            asp.verified_artifact_name(rs.TECHNICIAN_DARWIN, 12345, 2),
            "apple-signing-verified-technician-darwin-arm64-12345-2",
        )
        self.assertEqual(
            asp.verified_artifact_name(rs.COMMANDER_MACOS, 12345, 2),
            "apple-signing-verified-commander-darwin-arm64-12345-2",
        )
        self.assertTrue(asp.TARGETS[rs.STATION_DARWIN]["signing_enabled"])
        self.assertTrue(asp.TARGETS[rs.TECHNICIAN_DARWIN]["signing_enabled"])
        self.assertFalse(asp.TARGETS[rs.COMMANDER_MACOS]["signing_enabled"])
        for spec in asp.TARGETS.values():
            self.assertFalse(spec["verified_artifact_prefix"].startswith("release-"))

    @real_graph
    def test_real_graph_selects_affected_mac_products(self):
        for path, expected in (
            (
                "conn/apps/server/crates/conn-server/src/main.rs",
                {"apple_sign_station": True, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
            (
                "crates/agent/src/lib.rs",
                {"apple_sign_station": False, "apple_sign_technician": True, "apple_sign_commander": False},
            ),
            (
                "conn/apps/gpui/crates/conn-app/src/main.rs",
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": True},
            ),
            (
                "conn/apps/gpui/icons/Conn.icns",
                {"apple_sign_station": True, "apple_sign_technician": False, "apple_sign_commander": True},
            ),
            (
                "crates/gateway/src/main.rs",
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
            (
                "docs/start.mdx",
                {"apple_sign_station": False, "apple_sign_technician": False, "apple_sign_commander": False},
            ),
        ):
            with self.subTest(path=path):
                selected, _ = asp.select_targets(ROOT, [path], base="HEAD")
                self.assertEqual(selected, expected)


if __name__ == "__main__":
    unittest.main()
