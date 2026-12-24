"""Plan affected Apple signing-input targets for trusted green main pushes in ci.yml.

    python3 tools/ci-plan/apple_signing_plan.py <release-base> --release-base-kind promoted|push
    python3 tools/ci-plan/apple_signing_plan.py --paths <path>...

`<release-base>` is the trusted release baseline that `github.py release-base` resolves: the source
commit of the last successful Hub promotion (kind `promoted`), never the previous push's `before`, so an
intervening failed or unpromoted push cannot drop an earlier Apple signing or Darwin Technician change.
Only while no promotion has been recorded yet is it the push base (kind `push`). Any other kind
(`all`, or a missing one) plans no signing input: CI never signs everything for lack of a baseline.

Wraps `release_selection.py` so `.github/workflows/ci.yml` builds, attests, and verifies
unsigned Apple signing inputs ONLY for products affected by a push to protected `main` on
`hardimpactdev/orbit`, without adding local imports to `plan.py` (whose `PLANNER_MODULES`
set is copied onto Orbit nodes by `crates/agent/src/executor/instance/fleet/runtime.rs`).

Targets and signing posture:
- `remote-control-darwin-arm64`: standalone Orbit Remote Control.app with its nested helper.
- `station-darwin-arm64`: production automatic signing enabled (Agent Station, Conn Server.app).
- `technician-darwin-arm64`: production automatic signing enabled (Darwin Technician, `Orbit Agent.app`),
  reusing the exact unsigned `.zip` built by `ci.yml`'s `release-agent-darwin` job (no rebuild).
- `commander-darwin-arm64`: eligible-only production automatic signing enabled (Commander Desktop,
  Commander.app). ONLY verified official unsigned builds (`CONN_WEB_OFFICIAL_RELEASE=1`) carrying
  the approved matching signed CEF release tuple (`cef_pin_status == "pinned"`) execute
  `Authorize pinned Commander signing input` and upload
  `apple-signing-verified-commander-darwin-arm64-<run_id>-<run_attempt>`;
  `unpinned-bootstrap` builds never authorize signing and never upload a verified artifact.
- `commander-ios-arm64` (`apple_deliver_polar`): builds, attests, and verifies unsigned Conn iOS
  (`Conn.app`) signing input in `apple-signing-inputs.yml` (`build-ios` -> `attest-ios` ->
  `verify-ios`), producing `apple-signing-verified-commander-ios-arm64-<run_id>-<run_attempt>`
  (signed privately on physical `nick`; never signed on CI).
- Pinned Chromium runtime (`apple_deliver_chromium`): positive authorization marker in
  `Required checks` only when `conn/apps/gpui/scripts/chromium-pin.json` is added or its pinned
  CEF values change (independent GitHub release asset `cef-<ver>-g<rev>` / `conn-cef-macos-arm64.zip`,
  no per-app repacking or CI signing).
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import sys

import plan
import release_selection as rs

CANONICAL_REPOSITORY = "hardimpactdev/orbit"
PROTECTED_REF = "refs/heads/main"
CALLER_WORKFLOW = ".github/workflows/ci.yml"
SIGNER_WORKFLOW = ".github/workflows/apple-signing-inputs.yml"
CALLER_JOB_NAME = "Apple signing inputs"
POLAR_OUTPUT_KEY = "apple_deliver_polar"

CHROMIUM_PIN_PATH = "conn/apps/gpui/scripts/chromium-pin.json"
CHROMIUM_PIN_KEYS = ("cef_version", "platform", "upstream_sha256", "upstream_bytes")
CHROMIUM_PLATFORM = "macosarm64"
CHROMIUM_OUTPUT_KEY = "apple_deliver_chromium"
CHROMIUM_AUTHORIZE_JOB_NAME = "Required checks"
CHROMIUM_AUTHORIZE_STEP_NAME = "Authorize pinned Chromium runtime"
CHROMIUM_RELEASE_ASSET_NAME = "conn-cef-macos-arm64.zip"
COMMANDER_AUTHORIZE_STEP_NAME = "Authorize pinned Commander signing input"
COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME = "Record unpinned Commander bootstrap readiness"
CEF_VERSION_RE = re.compile(
    r"^(?P<ver>\d+\.\d+\.\d+)\+g(?P<rev>[0-9a-f]{7,})\+chromium-\d+\.\d+\.\d+\.\d+$"
)
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")

# Canonical Hub correlation contract for workflow-side Apple signing inputs.
# Final verified artifacts are uploaded ONLY by their isolated, pinned, no-checkout verify jobs
# AFTER `gh attestation verify` and archive/manifest invariants succeed.
TARGETS = {
    rs.STATION_DARWIN: {
        "output_key": "apple_sign_station",
        "signing_enabled": True,
        "stage_artifact_prefix": "apple-signing-stage-station-darwin-arm64",
        "verified_artifact_prefix": "apple-signing-verified-station-darwin-arm64",
        "build_job": f"{CALLER_JOB_NAME} / Build Station unsigned (macos-arm64)",
        "attest_job": f"{CALLER_JOB_NAME} / Attest Station unsigned provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify Station unsigned provenance",
        "verify_steps": (
            "Verify Station provenance and manifest",
            "Upload verified Station signing input",
            "Confirm verified Station artifact record",
        ),
    },
    rs.TECHNICIAN_DARWIN: {
        "output_key": "apple_sign_technician",
        "signing_enabled": True,
        "stage_artifact_prefix": "release-orbit-agent-darwin-arm64-attempt",
        "verified_artifact_prefix": "apple-signing-verified-technician-darwin-arm64",
        "build_job": "Build orbit-agent for macOS",
        "attest_job": f"{CALLER_JOB_NAME} / Attest Darwin Technician provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify Darwin Technician provenance",
        "verify_steps": (
            "Verify Darwin Technician provenance and archive",
            "Upload verified Darwin Technician signing input",
            "Confirm verified Darwin Technician artifact record",
        ),
    },
    rs.COMMANDER_MACOS: {
        "output_key": "apple_sign_commander",
        "signing_enabled": True,
        "stage_artifact_prefix": "apple-signing-stage-commander-darwin-arm64",
        "verified_artifact_prefix": "apple-signing-verified-commander-darwin-arm64",
        "build_job": f"{CALLER_JOB_NAME} / Build Commander unsigned (macos-arm64)",
        "attest_job": f"{CALLER_JOB_NAME} / Attest Commander unsigned provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify Commander unsigned provenance",
        "verify_steps": (
            "Verify Commander provenance and bundle",
            COMMANDER_AUTHORIZE_STEP_NAME,
            "Upload verified Commander signing input",
            "Confirm verified Commander artifact record",
        ),
        "unpinned_bootstrap_step": COMMANDER_UNPINNED_BOOTSTRAP_STEP_NAME,
    },
    rs.ORBIT_MACOS: {
        "output_key": "apple_sign_orbit",
        "signing_enabled": True,
        "stage_artifact_prefix": "apple-signing-stage-orbit-darwin-arm64",
        "verified_artifact_prefix": "apple-signing-verified-orbit-darwin-arm64",
        "build_job": f"{CALLER_JOB_NAME} / Build Orbit unsigned (macos-arm64)",
        "attest_job": f"{CALLER_JOB_NAME} / Attest Orbit unsigned provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify Orbit unsigned provenance",
        "verify_steps": (
            "Verify Orbit provenance and bundle",
            "Upload verified Orbit signing input",
            "Confirm verified Orbit artifact record",
        ),
    },
    rs.REMOTE_CONTROL: {
        "output_key": "apple_sign_remote_control",
        "signing_enabled": True,
        "stage_artifact_prefix": "apple-signing-stage-remote-control-darwin-arm64",
        "verified_artifact_prefix": "apple-signing-verified-remote-control-darwin-arm64",
        "build_job": f"{CALLER_JOB_NAME} / Build Remote Control unsigned (macos-arm64)",
        "attest_job": f"{CALLER_JOB_NAME} / Attest Remote Control unsigned provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify Remote Control unsigned provenance",
        "verify_steps": (
            "Verify Remote Control provenance and bundle",
            "Upload verified Remote Control signing input",
            "Confirm verified Remote Control artifact record",
        ),
    },
    rs.COMMANDER_IOS: {
        "output_key": POLAR_OUTPUT_KEY,
        "signing_enabled": True,
        "stage_artifact_prefix": "apple-signing-stage-commander-ios-arm64",
        "verified_artifact_prefix": "apple-signing-verified-commander-ios-arm64",
        "build_job": f"{CALLER_JOB_NAME} / Build iOS unsigned (ios-arm64)",
        "attest_job": f"{CALLER_JOB_NAME} / Attest iOS unsigned provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify iOS unsigned provenance",
        "verify_steps": (
            "Verify iOS provenance and bundle",
            "Upload verified iOS signing input",
            "Confirm verified iOS artifact record",
        ),
    },
}


# Index the complete CI contract by the spelling of the target. TARGETS stays
# the live workflow's vocabulary. iOS keeps its own neutral job and step names.
def _harmonized_target(target, legacy_label, label):
    spec = TARGETS[target].copy()
    for key in ("build_job", "attest_job", "verify_job", "unpinned_bootstrap_step"):
        if key in spec:
            spec[key] = spec[key].replace(legacy_label, label)
    spec["verify_steps"] = tuple(step.replace(legacy_label, label) for step in spec["verify_steps"])
    for key in ("stage_artifact_prefix", "verified_artifact_prefix"):
        spec[key] = spec[key].replace(target, rs.HARMONIZED_IDS[target])
    return spec


SIGNING_CONTRACTS = {
    **TARGETS,
    **{rs.HARMONIZED_IDS[target]: _harmonized_target(target, old, new) for target, old, new in (
        (rs.STATION_DARWIN, "Station", "Conn Server"),
        (rs.TECHNICIAN_DARWIN, "Darwin Technician", "Orbit Agent"),
        (rs.COMMANDER_MACOS, "Commander", "Conn"),
        (rs.COMMANDER_IOS, "iOS", "iOS"),
    )},
}


def verified_artifact_name(target: str, run_id: int | str, run_attempt: int | str) -> str:
    prefix = SIGNING_CONTRACTS[target]["verified_artifact_prefix"]
    return f"{prefix}-{run_id}-{run_attempt}"


def chromium_release_tag(cef_version: str) -> str:
    match = CEF_VERSION_RE.fullmatch(cef_version)
    if not match:
        raise ValueError(f"invalid CEF version {cef_version!r}")
    return f"cef-{match.group('ver')}-g{match.group('rev')}"


def parse_chromium_pin(text: str) -> dict[str, str | int]:
    """Validate `conn/apps/gpui/scripts/chromium-pin.json` strictly: exact 4 keys, exact types."""
    try:
        data = json.loads(text)
    except json.JSONDecodeError as error:
        raise ValueError(f"{CHROMIUM_PIN_PATH}: invalid JSON: {error}") from error
    if not isinstance(data, dict) or set(data) != set(CHROMIUM_PIN_KEYS):
        raise ValueError(
            f"{CHROMIUM_PIN_PATH}: expected exact keys {list(CHROMIUM_PIN_KEYS)}, "
            f"got {sorted(data) if isinstance(data, dict) else type(data).__name__}"
        )
    cef_version = data["cef_version"]
    platform = data["platform"]
    upstream_sha256 = data["upstream_sha256"]
    upstream_bytes = data["upstream_bytes"]
    if not isinstance(cef_version, str) or not CEF_VERSION_RE.fullmatch(cef_version):
        raise ValueError(f"{CHROMIUM_PIN_PATH}: invalid cef_version {cef_version!r}")
    if platform != CHROMIUM_PLATFORM:
        raise ValueError(f"{CHROMIUM_PIN_PATH}: platform must be {CHROMIUM_PLATFORM!r}, got {platform!r}")
    if not isinstance(upstream_sha256, str) or not SHA256_RE.fullmatch(upstream_sha256):
        raise ValueError(f"{CHROMIUM_PIN_PATH}: upstream_sha256 must be 64 lowercase hex chars")
    if type(upstream_bytes) is not int or upstream_bytes <= 0:
        raise ValueError(f"{CHROMIUM_PIN_PATH}: upstream_bytes must be a positive integer")
    return {
        "cef_version": cef_version,
        "platform": platform,
        "upstream_sha256": upstream_sha256,
        "upstream_bytes": upstream_bytes,
    }


def chromium_pin_changed(root: Path, paths: list[str], *, base: str | None = None) -> bool:
    """True ONLY when `conn/apps/gpui/scripts/chromium-pin.json` is added or its pinned values change."""
    if CHROMIUM_PIN_PATH not in paths:
        return False
    pin_file = root / CHROMIUM_PIN_PATH
    if not pin_file.exists() or pin_file.is_symlink() or not pin_file.is_file():
        return False
    current = parse_chromium_pin(pin_file.read_text(encoding="utf-8"))
    if base is None:
        return True
    old_text = rs.git_show(root, base, CHROMIUM_PIN_PATH)
    if old_text is None:
        return True
    try:
        previous = parse_chromium_pin(old_text)
    except ValueError:
        return True
    return current != previous


ZERO_SHA = re.compile(r"^0+$")
FULL_SHA = re.compile(r"^[0-9a-f]{40}$")


def empty_outputs() -> dict[str, bool]:
    return {
        **{spec["output_key"]: False for spec in TARGETS.values()},
        POLAR_OUTPUT_KEY: False,
        CHROMIUM_OUTPUT_KEY: False,
    }


RELEASE_BASE_KINDS = ("promoted", "push")


def is_eligible_main_push(*, event: str, ref: str, repository: str, base: str | None,
                          kind: str | None = "promoted") -> bool:
    """Only a push to refs/heads/main on hardimpactdev/orbit with a real release base commit, resolved
    from the last Hub promotion (or, before the first promotion, the push base)."""
    if event != "push" or ref != PROTECTED_REF or repository != CANONICAL_REPOSITORY:
        return False
    if kind not in RELEASE_BASE_KINDS:
        return False
    return bool(base and FULL_SHA.fullmatch(base) and not ZERO_SHA.fullmatch(base))


def select_targets(root: Path, paths: list[str], *, base: str | None = None) -> tuple[dict[str, bool], list[str]]:
    """Map changed paths to the Apple signing-input booleans using `release_selection.select`.

    - `station-darwin-arm64` runs when `release_selection` selects it.
    - `technician-darwin-arm64` runs when `release_selection` selects it AND `plan.py`'s
      `current_releases` includes it (guaranteeing `release-agent-darwin` built the `.tar.gz`
      in this same CI run with no duplicate build).
    - `commander-darwin-arm64` runs when `release_selection` selects it; eligible for Hub
      automatic signing ONLY when `verify-commander` confirms `cef_pin_status == "pinned"`
      (matching signed CEF release tuple) and executes `Authorize pinned Commander signing input` +
      verified upload (`unpinned-bootstrap` builds never upload a verified artifact and are never
      eligible).
    - `commander-ios-arm64` (`apple_deliver_polar`) is true when `release_selection` selects it
      (authorizes the positive marker step in `Required checks`; no CI iOS signing or workflow).
    - `apple_deliver_chromium` is true ONLY when `conn/apps/gpui/scripts/chromium-pin.json` is
      added or its pinned CEF values change (authorizes the positive marker step in
      `Required checks`; independent GitHub release asset, never packed per-app).

    Uncertainties for unrelated or unmapped paths (such as `apps/macos/` or exporter-only edits)
    are returned as diagnostics and never fabricate signing inputs or break `main` CI.
    """
    if not paths:
        return empty_outputs(), []
    chromium_changed = chromium_pin_changed(root, paths, base=base)
    answer = rs.select(root, paths, base=base)
    selected = empty_outputs()
    selected[CHROMIUM_OUTPUT_KEY] = chromium_changed
    for target in answer["artifacts"]:
        spec = SIGNING_CONTRACTS.get(target)
        if spec is None:
            continue
        if rs.logical_artifact(target) == rs.TECHNICIAN_DARWIN and target not in answer["current_releases"]:
            continue
        selected[spec["output_key"]] = True
    return selected, list(answer["uncertainties"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("base", nargs="?",
                        help="the release base to diff against HEAD (github.py release-base)")
    parser.add_argument("--release-base-kind", default="promoted", choices=("promoted", "push", "all"),
                        help="how the release base was resolved; `all` plans no signing input")
    parser.add_argument("--supplement-agent-base", default="",
                        help="older builds-main orbit-agent base when unpromoted main push recovers a missed Agent build")
    parser.add_argument("--paths", nargs="+", help="explicit changed paths (local testing)")
    parser.add_argument("--event", default=os.environ.get("GITHUB_EVENT_NAME", "push"))
    parser.add_argument("--ref", default=os.environ.get("GITHUB_REF", PROTECTED_REF))
    parser.add_argument("--repository", default=os.environ.get("GITHUB_REPOSITORY", CANONICAL_REPOSITORY))
    args = parser.parse_args(argv)

    root = Path(plan.run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
    if args.paths is not None:
        if not (args.event == "push" and args.ref == PROTECTED_REF and args.repository == CANONICAL_REPOSITORY):
            outputs, uncertainties = empty_outputs(), []
        else:
            outputs, uncertainties = select_targets(root, list(args.paths), base=args.base)
    else:
        if not is_eligible_main_push(
            event=args.event, ref=args.ref, repository=args.repository, base=args.base,
            kind=args.release_base_kind,
        ):
            outputs, uncertainties = empty_outputs(), []
        else:
            changed = sorted(plan.changed_paths(root, args.base))
            outputs, uncertainties = select_targets(root, changed, base=args.base)
            agent_base = (args.supplement_agent_base or "").strip()
            if (
                agent_base
                and agent_base != args.base
                and FULL_SHA.fullmatch(agent_base)
                and not ZERO_SHA.fullmatch(agent_base)
                and not outputs.get("apple_sign_technician")
            ):
                agent_changed = sorted(plan.changed_paths(root, agent_base))
                agent_outputs, _ = select_targets(root, agent_changed, base=agent_base)
                if agent_outputs.get("apple_sign_technician"):
                    outputs["apple_sign_technician"] = True

    for note in uncertainties:
        print(f"apple-signing-plan note (non-blocking): {note}", file=sys.stderr)
    for key, value in outputs.items():
        print(f"{key}={json.dumps(value)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
