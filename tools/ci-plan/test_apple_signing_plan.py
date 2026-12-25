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
import plan
import release_selection as rs
import surfaces

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
_CACHE: dict = {}
real_graph = unittest.skipUnless(
    os.environ.get("ORBIT_TEST_RELEASE_GRAPH") == "1",
    "reads the real Cargo graphs; set ORBIT_TEST_RELEASE_GRAPH=1",
)


def setUpModule():
    real_conn, real_metadata, real_graphs, real_cm = (
        rs.load_conn,
        plan.metadata,
        surfaces.load_graphs,
        surfaces.cargo_metadata,
    )
    resolved_root = ROOT.resolve()

    def load_conn(root):
        key = ("conn", Path(root).resolve())
        if key not in _CACHE:
            _CACHE[key] = real_conn(root)
        return _CACHE[key]

    def metadata(root):
        key = ("orbit", Path(root).resolve())
        if key not in _CACHE:
            _CACHE[key] = real_metadata(root)
        return _CACHE[key]

    def load_graphs(root):
        key = ("graphs", Path(root).resolve())
        if key not in _CACHE:
            _CACHE[key] = real_graphs(root)
        return _CACHE[key]

    def cargo_metadata(root, folder):
        resolved = Path(root).resolve()
        if resolved == resolved_root:
            key = ("cm", resolved, folder)
            if key not in _CACHE:
                _CACHE[key] = real_cm(root, folder)
            return _CACHE[key]
        return real_cm(root, folder)

    for patcher in (
        mock.patch.object(rs, "load_conn", load_conn),
        mock.patch.object(plan, "metadata", metadata),
        mock.patch.object(surfaces, "load_graphs", load_graphs),
        mock.patch.object(surfaces, "cargo_metadata", cargo_metadata),
    ):
        patcher.start()
        unittest.addModuleCleanup(patcher.stop)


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


class ReleaseBaseTests(unittest.TestCase):
    """Signing selection diffs from the last promoted release, never the previous push's `before`."""

    STATION_PATH = "conn/apps/server/crates/conn-server/src/main.rs"
    TECHNICIAN_PATH = "crates/agent/src/main.rs"

    def _git(self, root, *args):
        return subprocess.run(["git", *args], cwd=root, check=True, capture_output=True,
                              text=True).stdout.strip()

    def _history(self):
        """promoted (P) -> failed push touching Station (F) -> failed push touching the Technician (G)
        -> current push touching only docs (C)."""
        import tempfile

        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        self._git(root, "init", "-q", "-b", "main")
        self._git(root, "config", "user.email", "ci@example.invalid")
        self._git(root, "config", "user.name", "CI")
        commits = {}
        for name, path in (("P", "README.md"), ("F", self.STATION_PATH), ("G", self.TECHNICIAN_PATH),
                           ("C", "docs/index.mdx")):
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(f"{name}\n")
            self._git(root, "add", "-A")
            self._git(root, "commit", "-q", "-m", name)
            commits[name] = self._git(root, "rev-parse", "HEAD")
        return root, commits

    def _select(self, root, paths, *, base=None):
        artifacts = []
        if self.STATION_PATH in paths:
            artifacts += [rs.STATION_LINUX, rs.CONN_SERVER_DARWIN]
        if self.TECHNICIAN_PATH in paths:
            artifacts += [rs.TECHNICIAN_LINUX, rs.AGENT_DARWIN]
        return {"artifacts": {a: ["reason"] for a in artifacts},
                "current_releases": [a for a in artifacts if a in (rs.TECHNICIAN_LINUX, rs.AGENT_DARWIN)],
                "uncertainties": []}

    def _plan(self, root, base):
        with mock.patch.object(rs, "select", side_effect=self._select), \
                mock.patch.object(asp, "chromium_pin_changed", return_value=False):
            return asp.select_targets(root, sorted(plan.changed_paths(root, base)), base=base)[0]

    def test_intervening_failed_pushes_stay_in_the_promoted_diff(self):
        root, c = self._history()
        from_promoted = self._plan(root, c["P"])
        self.assertTrue(from_promoted["apple_sign_conn_server"])
        self.assertTrue(from_promoted["apple_sign_agent"])
        # The previous push's `before` (G) would have dropped both failed pushes' signing inputs.
        from_before = self._plan(root, c["G"])
        self.assertEqual(from_before, asp.empty_outputs())

    def test_missed_promotion_keeps_every_unpromoted_change(self):
        root, c = self._history()
        # F's CI passed but the Hub never promoted it: the baseline is still P.
        self.assertTrue(self._plan(root, c["P"])["apple_sign_conn_server"])
        # Only once F is promoted does the Station drop out of the signing selection.
        promoted_f = self._plan(root, c["F"])
        self.assertFalse(promoted_f["apple_sign_conn_server"])
        self.assertTrue(promoted_f["apple_sign_agent"])

    def test_release_base_validation_gates_signing(self):
        sha = "a" * 40
        self.assertTrue(asp.is_eligible_main_push(
            event="push", ref="refs/heads/main", repository="hardimpactdev/orbit", base=sha))
        for base in ("all", "abc", "", None, "0" * 40):
            with self.subTest(base=base):
                self.assertFalse(asp.is_eligible_main_push(
                    event="push", ref="refs/heads/main", repository="hardimpactdev/orbit", base=base))

    def test_cli_plans_nothing_without_a_release_base(self):
        proc = subprocess.run(
            [sys.executable, str(HERE / "apple_signing_plan.py"), "--event", "push", "--ref", "refs/heads/main",
             "--repository", "hardimpactdev/orbit", "all"],
            cwd=ROOT, capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("true", proc.stdout)
        self.assertEqual(len(proc.stdout.strip().splitlines()), len(asp.empty_outputs()))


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
                [rs.STATION_LINUX, rs.CONN_SERVER_DARWIN],
                [],
                {
                    "apple_sign_conn_server": True,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "technician with current_releases",
                [rs.TECHNICIAN_LINUX, rs.AGENT_DARWIN],
                [rs.TECHNICIAN_LINUX, rs.AGENT_DARWIN],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": True,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "technician without current_releases (workflow-only edit where release-agent-darwin skips)",
                [rs.AGENT_DARWIN],
                [],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "commander only",
                [rs.CONN_MACOS],
                [],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": True,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "orbit app only",
                [rs.ORBIT_MACOS],
                [],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": True,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "Conn.icns affects station and commander only",
                [rs.CONN_SERVER_DARWIN, rs.CONN_MACOS],
                [],
                {
                    "apple_sign_conn_server": True,
                    "apple_sign_agent": False,
                    "apple_sign_conn": True,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "hub only affects no Mac or Polar target",
                [rs.HUB],
                [rs.HUB],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "iOS only sets apple_deliver_polar without macOS signing targets",
                [rs.COMMANDER_IOS],
                [],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": True,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "docs or tests only",
                [],
                [],
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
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

    def test_remote_control_signs_independently_of_station(self):
        with mock.patch.object(rs, "select", return_value=self._mock_select([rs.REMOTE_CONTROL], [])):
            selected, _ = asp.select_targets(ROOT, ["apps/remote-control/src/main.rs"])
        self.assertEqual(selected, asp.empty_outputs() | {"apple_sign_remote_control": True})
        self.assertEqual(asp.verified_artifact_name(rs.REMOTE_CONTROL, 12345, 2),
                         "apple-signing-verified-remote-control-darwin-arm64-12345-2")

    def test_egress_only_keeps_technician_signing_without_remote_control(self):
        def orbit(root, paths, result, current, base, unknown):
            result.add((rs.AGENT_DARWIN,), "agent uses orbit-proto", paths[0])
            return {"releases": {"orbit-agent"}, "gated": set(), "attributed": {}}

        with (
            mock.patch.object(rs, "orbit_current", return_value=plan.Plan([], [], ["orbit-agent"], False, False)),
            mock.patch.object(rs, "_orbit", orbit),
            mock.patch.object(rs, "_conn"),
            mock.patch.object(rs, "remote_control_features", return_value={ROOT / "crates/proto": set()}),
        ):
            egress = "crates/proto/src/egress.rs"
            selected, _ = asp.select_targets(ROOT, [egress])
            self.assertEqual(selected, asp.empty_outputs() | {"apple_sign_agent": True})
            mixed, _ = asp.select_targets(ROOT, [egress, "crates/proto/src/lib.rs"])
            self.assertEqual(mixed, selected | {"apple_sign_remote_control": True})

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
            ["--event", "pull_request", "--paths", "conn/apps/ios/Conn/ConnApp.swift"],
            ["--event", "push", "--ref", "refs/heads/feature", "--paths", "conn/apps/ios/Conn/ConnApp.swift"],
            ["--event", "push", "--repository", "fork/orbit", "--paths", "conn/apps/ios/Conn/ConnApp.swift"],
            ["--event", "pull_request", "--paths", "conn/apps/gpui/scripts/chromium-pin.json"],
            ["--event", "push", "--ref", "refs/tags/cef-156.0.26-g8ea0c73", "--paths", "conn/apps/gpui/scripts/chromium-pin.json"],
            ["--event", "push", "--repository", "fork/orbit", "--paths", "conn/apps/gpui/scripts/chromium-pin.json"],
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
                        "apple_sign_conn_server": "false",
                        "apple_sign_agent": "false",
                        "apple_sign_conn": "false",
                        "apple_sign_orbit": "false",
                        "apple_sign_remote_control": "false",
                        "apple_deliver_polar": "false",
                        "apple_deliver_chromium": "false",
                    },
                )

    def test_harmonized_contracts_keep_jobs_distinct_and_output_keys_stable(self):
        targets = {
            "conn-server-darwin-arm64": ("Conn Server", "manifest"),
            "agent-darwin-arm64": ("Orbit Agent", "archive"),
            "conn-darwin-arm64": ("Conn", "bundle"),
            "conn-ios-arm64": ("iOS", "bundle"),
        }
        seen = set()
        for target, (label, kind) in targets.items():
            spec = asp.SIGNING_CONTRACTS[target]
            self.assertEqual(asp.verified_artifact_name(target, 35, 2), f"apple-signing-verified-{target}-35-2")
            agent = label == "Orbit Agent"
            platform = "ios-arm64" if label == "iOS" else "macos-arm64"
            subject = label if agent else f"{label} unsigned"
            self.assertEqual(spec["stage_artifact_prefix"], "release-orbit-agent-darwin-arm64-attempt" if agent
                             else f"apple-signing-stage-{target}")
            self.assertEqual(spec["build_job"], "Build orbit-agent for macOS" if agent
                             else f"Apple signing inputs / Build {subject} ({platform})")
            for job in ("Attest", "Verify"):
                self.assertEqual(spec[f"{job.lower()}_job"], f"Apple signing inputs / {job} {subject} provenance")
            for key in ("build_job", "attest_job", "verify_job"):
                self.assertNotIn(spec[key], seen)
                seen.add(spec[key])
            steps = [f"Verify {label} provenance and {kind}", f"Upload verified {label} signing input",
                     f"Confirm verified {label} artifact record"]
            if label == "Conn":
                steps.insert(1, "Authorize pinned Conn signing input")
                self.assertEqual(spec["unpinned_bootstrap_step"], "Record unpinned Conn bootstrap readiness")
            self.assertEqual(spec["verify_steps"], tuple(steps))

        selection = {"artifacts": targets, "current_releases": ["agent-darwin-arm64"], "uncertainties": []}
        with mock.patch.object(rs, "select", return_value=selection):
            outputs, _ = asp.select_targets(ROOT, ["changed"])
            self.assertEqual({key for key, value in outputs.items() if value},
                             {"apple_sign_conn_server", "apple_sign_agent", "apple_sign_conn", "apple_deliver_polar"})
            selection["current_releases"] = ["technician-darwin-arm64"]
            self.assertFalse(asp.select_targets(ROOT, ["changed"])[0]["apple_sign_agent"])

    def test_contract_constants_and_verified_artifact_names(self):
        self.assertEqual(
            asp.verified_artifact_name(rs.CONN_SERVER_DARWIN, 12345, 2),
            "apple-signing-verified-conn-server-darwin-arm64-12345-2",
        )
        self.assertEqual(
            asp.verified_artifact_name(rs.AGENT_DARWIN, 12345, 2),
            "apple-signing-verified-agent-darwin-arm64-12345-2",
        )
        self.assertEqual(
            asp.verified_artifact_name(rs.CONN_MACOS, 12345, 2),
            "apple-signing-verified-conn-darwin-arm64-12345-2",
        )
        self.assertEqual(
            asp.verified_artifact_name(rs.ORBIT_MACOS, 12345, 2),
            "apple-signing-verified-orbit-darwin-arm64-12345-2",
        )
        self.assertEqual(
            asp.verified_artifact_name(rs.COMMANDER_IOS, 12345, 2),
            "apple-signing-verified-commander-ios-arm64-12345-2",
        )
        self.assertTrue(asp.TARGETS[rs.CONN_SERVER_DARWIN]["signing_enabled"])
        self.assertTrue(asp.TARGETS[rs.AGENT_DARWIN]["signing_enabled"])
        self.assertTrue(asp.TARGETS[rs.CONN_MACOS]["signing_enabled"])
        self.assertTrue(asp.TARGETS[rs.ORBIT_MACOS]["signing_enabled"])
        self.assertTrue(asp.TARGETS[rs.COMMANDER_IOS]["signing_enabled"])
        self.assertEqual(
            asp.CONN_AUTHORIZE_STEP_NAME,
            "Authorize pinned Conn signing input",
        )
        self.assertEqual(
            asp.CONN_UNPINNED_BOOTSTRAP_STEP_NAME,
            "Record unpinned Conn bootstrap readiness",
        )
        self.assertIn(
            asp.CONN_AUTHORIZE_STEP_NAME,
            asp.TARGETS[rs.CONN_MACOS]["verify_steps"],
        )
        self.assertEqual(
            asp.TARGETS[rs.CONN_MACOS]["unpinned_bootstrap_step"],
            asp.CONN_UNPINNED_BOOTSTRAP_STEP_NAME,
        )
        self.assertEqual(asp.POLAR_OUTPUT_KEY, "apple_deliver_polar")
        self.assertEqual(asp.CHROMIUM_OUTPUT_KEY, "apple_deliver_chromium")
        self.assertEqual(asp.CHROMIUM_AUTHORIZE_JOB_NAME, "Required checks")
        self.assertEqual(asp.CHROMIUM_AUTHORIZE_STEP_NAME, "Authorize pinned Chromium runtime")
        self.assertEqual(asp.CHROMIUM_RELEASE_ASSET_NAME, "conn-cef-macos-arm64.zip")
        self.assertEqual(
            asp.chromium_release_tag("156.0.26+g8ea0c73+chromium-156.0.8078.88"),
            "cef-156.0.26-g8ea0c73",
        )
        for spec in asp.TARGETS.values():
            self.assertFalse(spec["verified_artifact_prefix"].startswith("release-"))
        # Runs of commits before the renames stay readable by their own complete contract.
        legacy = {
            "station-darwin-arm64": (rs.CONN_SERVER_DARWIN, "Station"),
            "technician-darwin-arm64": (rs.AGENT_DARWIN, "Darwin Technician"),
            "commander-darwin-arm64": (rs.CONN_MACOS, "Commander"),
        }
        self.assertEqual(set(asp.LEGACY_TARGETS), set(legacy))
        for name, (target, label) in legacy.items():
            spec = asp.SIGNING_CONTRACTS[name]
            self.assertEqual(asp.verified_artifact_name(name, 12345, 2), f"apple-signing-verified-{name}-12345-2")
            self.assertEqual(spec["output_key"], asp.TARGETS[target]["output_key"])
            self.assertTrue(all(label in step for step in spec["verify_steps"]), spec["verify_steps"])
            self.assertIn(label, spec["attest_job"])
            self.assertEqual(rs.logical_artifact(name), target)
        self.assertEqual(asp.LEGACY_TARGETS["technician-darwin-arm64"]["stage_artifact_prefix"],
                         "release-orbit-agent-darwin-arm64-attempt")

    def test_commander_verify_step_accepts_legacy_and_nested_cef_host_layouts(self):
        import yaml

        wf = yaml.safe_load(
            (ROOT / ".github/workflows/apple-signing-inputs.yml").read_text(encoding="utf-8")
        )
        steps = wf["jobs"]["verify-conn"]["steps"]
        names = [step.get("name") for step in steps]
        for step_name in asp.TARGETS[rs.CONN_MACOS]["verify_steps"]:
            self.assertIn(step_name, names)
        script = next(
            step["run"] for step in steps
            if step.get("name") == "Verify Conn provenance and bundle"
        )
        # Both layouts are named, and the nested host carries its own bundle identifier.
        self.assertIn('Contents/Helpers/Conn CEF Host.app/', script)
        self.assertIn('"dev.hardimpact.conn.cef-host"', script)
        self.assertIn('expected_host_macos = {"conn-cef-host", "conn-cef-helper", "conn-cef-renderer"}', script)
        self.assertIn('nested_macos = {"conn", "conn-browser-panel", "conn-database-helper"}', script)
        self.assertIn("mixed Conn layout", script)
        # conn-panel-service is an optional, non-empty flat helper in both layouts; the exact
        # required sets above stay unchanged so bundles without it remain valid.
        self.assertIn('optional_macos = {"conn-panel-service"}', script)
        self.assertIn("required_macos_entries = macos_entries - optional_macos", script)
        self.assertIn("if required_macos_entries != nested_macos:", script)
        self.assertIn("if required_macos_entries != legacy_macos:", script)
        self.assertIn("must be non-empty", script)
        self.assertNotIn("conn-panel-service", script.split("expected_host_macos = ", 1)[1].split("\n", 1)[0])
        # Any _CodeSignature entry, in the outer or the nested bundle, is rejected.
        self.assertIn('any("_CodeSignature" in name for name in names)', script)
        # OrbitCef* stays validated on the outer Conn.app plist only.
        self.assertNotIn("host_info.get(\"OrbitCef", script)
        self.assertIn('info = plistlib.loads(zf.read(f"{app_root}Contents/Info.plist"))', script)

    def test_tracked_chromium_pin_file_schema_and_archive_rs_alignment(self):
        pin_path = ROOT / asp.CHROMIUM_PIN_PATH
        self.assertTrue(pin_path.is_file() and not pin_path.is_symlink())
        raw = json.loads(pin_path.read_text(encoding="utf-8"))
        self.assertEqual(set(raw), {"cef_version", "platform", "upstream_sha256", "upstream_bytes"})
        parsed = asp.parse_chromium_pin(pin_path.read_text(encoding="utf-8"))
        self.assertEqual(
            parsed,
            {
                "cef_version": "156.0.26+g8ea0c73+chromium-156.0.8078.88",
                "platform": "macosarm64",
                "upstream_sha256": "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6",
                "upstream_bytes": 134979837,
            },
        )
        self.assertIs(type(parsed["upstream_bytes"]), int)
        # Keep tracked pin aligned with conn-web/src/archive.rs.
        archive_rs = (ROOT / "conn/apps/gpui/crates/conn-web/src/archive.rs").read_text(encoding="utf-8")
        self.assertIn(f'"{parsed["cef_version"]}"', archive_rs)
        self.assertIn(f'"{parsed["upstream_sha256"]}"', archive_rs)

        # Reject extra/missing keys, wrong platform, bool/string bytes, or bad sha256/version.
        for bad in (
            dict(parsed, extra="nope"),
            {k: v for k, v in parsed.items() if k != "upstream_bytes"},
            dict(parsed, platform="macosx64"),
            dict(parsed, upstream_bytes=str(parsed["upstream_bytes"])),
            dict(parsed, upstream_bytes=True),
            dict(parsed, upstream_bytes=0),
            dict(parsed, upstream_sha256="not-hex"),
            dict(parsed, cef_version="156.0.26"),
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                asp.parse_chromium_pin(json.dumps(bad))

    def test_chromium_pin_change_detection_handles_initial_add_edit_noop_and_non_pin(self):
        import tempfile

        base_pin = {
            "cef_version": "156.0.26+g8ea0c73+chromium-156.0.8078.88",
            "platform": "macosarm64",
            "upstream_sha256": "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6",
            "upstream_bytes": 134979837,
        }
        bumped_pin = dict(
            base_pin,
            cef_version="156.0.27+gdeadbeef+chromium-156.0.8078.99",
            upstream_sha256="a" * 64,
            upstream_bytes=135000000,
        )
        with tempfile.TemporaryDirectory() as tmp:
            fake_root = Path(tmp)
            pin_file = fake_root / asp.CHROMIUM_PIN_PATH
            pin_file.parent.mkdir(parents=True)
            pin_file.write_text(json.dumps(base_pin, indent=2) + "\n", encoding="utf-8")

            # Initial addition (absent at base) -> True.
            with mock.patch.object(rs, "git_show", return_value=None):
                self.assertTrue(asp.chromium_pin_changed(fake_root, [asp.CHROMIUM_PIN_PATH], base="a" * 40))

            # Unrelated Conn path or app version file only -> False.
            for unrelated in (
                "conn/apps/gpui/Cargo.toml",
                "conn/apps/gpui/crates/conn-app/src/main.rs",
                "conn/apps/server/crates/conn-server/src/main.rs",
            ):
                with mock.patch.object(rs, "git_show", return_value=json.dumps(base_pin)):
                    self.assertFalse(asp.chromium_pin_changed(fake_root, [unrelated], base="a" * 40), unrelated)

            # Whitespace-only edit with identical pin values -> False.
            with mock.patch.object(rs, "git_show", return_value=json.dumps(base_pin, separators=(",", ":"))):
                self.assertFalse(asp.chromium_pin_changed(fake_root, [asp.CHROMIUM_PIN_PATH], base="a" * 40))

            # Changing pinned CEF version/sha/bytes -> True.
            pin_file.write_text(json.dumps(bumped_pin, indent=2) + "\n", encoding="utf-8")
            with mock.patch.object(rs, "git_show", return_value=json.dumps(base_pin)):
                self.assertTrue(asp.chromium_pin_changed(fake_root, [asp.CHROMIUM_PIN_PATH], base="a" * 40))

            # Deleted pin file -> False.
            pin_file.unlink()
            with mock.patch.object(rs, "git_show", return_value=json.dumps(base_pin)):
                self.assertFalse(asp.chromium_pin_changed(fake_root, [asp.CHROMIUM_PIN_PATH], base="a" * 40))

    @real_graph
    def test_real_graph_selects_affected_mac_products(self):
        for path, expected in (
            ("crates/proto/src/egress.rs", False),
            ("crates/proto/src/lib.rs", True),
            ("crates/core-yaml/src/bin/nightly/main.rs", False),
            ("crates/core-yaml/src/bin/provider-releases/main.rs", False),
            (rs.CORE_YAML, True),
            ("rust-toolchain.toml", True),
        ):
            with self.subTest(path=path):
                selected, uncertainties = asp.select_targets(ROOT, [path], base="HEAD")
                self.assertEqual(uncertainties, [])
                self.assertEqual(selected["apple_sign_remote_control"], expected)

        # Changing only chromium-pin.json selects conn-gpui + tooling with zero unknown paths,
        # triggers ONLY apple_deliver_chromium (no per-app Commander/Station/Technician/Polar rebuild).
        sel = surfaces.select({asp.CHROMIUM_PIN_PATH}, ROOT)
        self.assertEqual(sel.unknown, [])
        self.assertEqual(sel.jobs(), {"conn-gpui", "tooling"})
        with mock.patch.object(rs, "git_show", return_value=None):
            selected, uncertainties = asp.select_targets(ROOT, [asp.CHROMIUM_PIN_PATH], base="HEAD")
        self.assertEqual(uncertainties, [])
        self.assertEqual(
            selected,
            {
                "apple_sign_conn_server": False,
                "apple_sign_agent": False,
                "apple_sign_conn": False,
                "apple_sign_orbit": False,
                "apple_sign_remote_control": False,
                "apple_deliver_polar": False,
                "apple_deliver_chromium": True,
            },
        )

        # Changing only conn/apps/gpui/Cargo.toml's workspace version (without changing chromium-pin.json)
        # triggers ONLY apple_sign_conn (never apple_deliver_chromium), deterministically.
        gpui_toml = (ROOT / "conn/apps/gpui/Cargo.toml").read_text(encoding="utf-8")
        older_gpui_toml = gpui_toml.replace('version = "0.1.0"', 'version = "0.0.9"', 1)
        self.assertNotEqual(older_gpui_toml, gpui_toml)
        with mock.patch.object(rs, "git_show", return_value=older_gpui_toml):
            selected, uncertainties = asp.select_targets(ROOT, ["conn/apps/gpui/Cargo.toml"], base="HEAD")
        self.assertEqual(uncertainties, [])
        self.assertEqual(
            selected,
            {
                "apple_sign_conn_server": False,
                "apple_sign_agent": False,
                "apple_sign_conn": True,
                "apple_sign_orbit": False,
                "apple_sign_remote_control": False,
                "apple_deliver_polar": False,
                "apple_deliver_chromium": False,
            },
        )

        for path, expected in (
            ("apps/remote-control/src/main.rs", asp.empty_outputs() | {"apple_sign_remote_control": True}),
            (
                "conn/apps/server/crates/conn-server/src/main.rs",
                {
                    "apple_sign_conn_server": True,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "crates/agent/src/lib.rs",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": True,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/gpui/crates/conn-app/src/main.rs",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": True,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/gpui/icons/Conn.icns",
                {
                    "apple_sign_conn_server": True,
                    "apple_sign_agent": False,
                    "apple_sign_conn": True,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/ios/project.yml",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": True,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/crates/conn-ffi/src/lib.rs",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": True,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/gpui/scripts/bundle-app.sh",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": True,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/gpui/scripts/chromium_runtime.py",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/gpui/scripts/test_mini_sign_chromium_runtime.py",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/gpui/scripts/test-bundle-app.sh",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/ios/scripts/check_project.py",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "conn/apps/ios/scripts/test_ios_release.py",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "crates/hub/src/main.rs",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "apps/macos/Sources/OrbitApp/OrbitApp.swift",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": True,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "apps/macos/Resources/Orbit.icns",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": True,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": True,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "scripts/package-orbit-agent-app.sh",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": True,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "apps/macos/Tests/OrbitCoreTests/ModelsTests.swift",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
            (
                "docs/start.mdx",
                {
                    "apple_sign_conn_server": False,
                    "apple_sign_agent": False,
                    "apple_sign_conn": False,
                    "apple_sign_orbit": False,
                    "apple_sign_remote_control": False,
                    "apple_deliver_polar": False,
                    "apple_deliver_chromium": False,
                },
            ),
        ):
            with self.subTest(path=path):
                selected, _ = asp.select_targets(ROOT, [path], base="HEAD")
                self.assertEqual(selected, expected)

        # Older checkouts also embed Conn's script through the Polar delivery module.
        includes = surfaces.orbit_included_by(ROOT)
        ios_scripts = sorted(
            path for path, sources in includes.items()
            if Path(path).name == "ios_release.py" and any(src.startswith("crates/agent/") for src in sources)
        )
        agent_script = "crates/agent/src/macos/ios_release.py"
        self.assertIn(agent_script, ios_scripts)
        self.assertIn("crates/agent/src/macos/ios_delivery.rs", includes[agent_script])
        polar = "crates/agent/src/macos/polar_release.rs"
        conn_script = "conn/apps/ios/scripts/ios_release.py"
        if (ROOT / polar).is_file():
            self.assertIn(polar, includes.get(conn_script, set()))
        else:
            self.assertNotIn(conn_script, ios_scripts)
            with self.subTest(path=conn_script):
                selected, uncertainties = asp.select_targets(ROOT, [conn_script], base="HEAD")
                self.assertEqual(uncertainties, [])
                self.assertEqual(selected, asp.empty_outputs())
                orbit, sel = plan.plan_paths(ROOT, {conn_script}, base="HEAD")
                self.assertEqual(sel.unknown, [])
                self.assertEqual(set(json.loads(plan.outputs(orbit, sel)["selected"])), {"conn-ios", "lint", "tooling"})
                self.assertEqual(orbit.releases, [])
                conn_release = rs.select(ROOT, [conn_script], base="HEAD")
                self.assertEqual(conn_release["uncertainties"], [])
                self.assertEqual(conn_release["artifacts"], {})
                self.assertEqual(conn_release["current_releases"], [])

        agent_jobs = {"lint", "macos-agent", "nats", "rust", "rust-clippy"}
        script_jobs = {
            path: agent_jobs | {"tooling"} | ({"conn-ios"} if path.startswith("conn/") else set())
            for path in ios_scripts
        }
        script_jobs["conn/apps/gpui/scripts/mini_sign_chromium_runtime.py"] = agent_jobs | {"conn-gpui"}
        for path, expected in script_jobs.items():
            with self.subTest(path=path):
                selected, uncertainties = asp.select_targets(ROOT, [path], base="HEAD")
                self.assertEqual(uncertainties, [])
                self.assertEqual(selected, asp.empty_outputs() | {"apple_sign_agent": True})
            with self.subTest(embedded_agent_script=path):
                self.assertIn(path, includes)
                orbit, sel = plan.plan_paths(ROOT, {path}, base="HEAD")
                out = plan.outputs(orbit, sel)
                self.assertEqual(sel.unknown, [])
                self.assertTrue(out["agent_changed"])
                self.assertTrue(out["macos_agent"])
                self.assertFalse(out["gateway_changed"])
                self.assertEqual(orbit.releases, ["orbit-agent"])
                self.assertIn("orbit-agent", orbit.packages)
                self.assertEqual(set(json.loads(out["selected"])), expected)
                rs_out = rs.select(ROOT, [path], base="HEAD")
                self.assertEqual(rs_out["uncertainties"], [])
                self.assertEqual(set(rs_out["artifacts"]), {rs.TECHNICIAN_LINUX, rs.AGENT_DARWIN})
                self.assertEqual(rs_out["current_releases"], [rs.TECHNICIAN_LINUX, rs.AGENT_DARWIN])


if __name__ == "__main__":
    unittest.main()
