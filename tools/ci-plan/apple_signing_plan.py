"""Plan affected Apple signing-input targets for trusted green main pushes in ci.yml.

    python3 tools/ci-plan/apple_signing_plan.py <base>
    python3 tools/ci-plan/apple_signing_plan.py --paths <path>...

Wraps `release_selection.py` so `.github/workflows/ci.yml` builds, attests, and verifies
unsigned Apple signing inputs ONLY for products affected by a push to protected `main` on
`hardimpactdev/orbit`, without adding local imports to `plan.py` (whose `PLANNER_MODULES`
set is copied onto Orbit nodes by `crates/agent/src/executor/instance/fleet/runtime.rs`).

Targets and signing posture:
- `station-darwin-arm64`: production automatic signing enabled (Agent Station, Conn Server.app).
- `technician-darwin-arm64`: production automatic signing enabled (Darwin Technician, orbit-agent),
  reusing the exact `.tar.gz` built by `ci.yml`'s `release-agent-darwin` job (no rebuild).
- `commander-darwin-arm64`: packaged separately for signing-readiness only; automatic signing
  remains gated on Chromium/CEF (`ApprovedBundle::ConnGpui.is_release_signing_enabled() == false`).
- `commander-ios-arm64` (`apple_deliver_polar`): positive authorization marker in `Required checks`
  only (iOS is signed privately on physical `nick` after guest tests; never signed on CI).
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
POLAR_AUTHORIZE_JOB_NAME = "Required checks"
POLAR_AUTHORIZE_STEP_NAME = "Authorize verified Polar build"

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
        "signing_enabled": False,
        "stage_artifact_prefix": "apple-signing-stage-commander-darwin-arm64",
        "verified_artifact_prefix": "apple-signing-verified-commander-darwin-arm64",
        "build_job": f"{CALLER_JOB_NAME} / Build Commander unsigned (macos-arm64)",
        "attest_job": f"{CALLER_JOB_NAME} / Attest Commander unsigned provenance",
        "verify_job": f"{CALLER_JOB_NAME} / Verify Commander unsigned provenance",
        "verify_steps": (
            "Verify Commander provenance and bundle",
            "Upload verified Commander signing input",
            "Confirm verified Commander artifact record",
        ),
    },
}


def verified_artifact_name(target: str, run_id: int | str, run_attempt: int | str) -> str:
    prefix = TARGETS[target]["verified_artifact_prefix"]
    return f"{prefix}-{run_id}-{run_attempt}"

ZERO_SHA = re.compile(r"^0+$")


def empty_outputs() -> dict[str, bool]:
    return {
        **{spec["output_key"]: False for spec in TARGETS.values()},
        POLAR_OUTPUT_KEY: False,
    }


def is_eligible_main_push(*, event: str, ref: str, repository: str, base: str | None) -> bool:
    """Only a non-empty push to refs/heads/main on hardimpactdev/orbit with a real base commit."""
    if event != "push" or ref != PROTECTED_REF or repository != CANONICAL_REPOSITORY:
        return False
    return bool(base and not ZERO_SHA.fullmatch(base))


def select_targets(root: Path, paths: list[str], *, base: str | None = None) -> tuple[dict[str, bool], list[str]]:
    """Map changed paths to the three Apple signing-input booleans using `release_selection.select`.

    - `station-darwin-arm64` runs when `release_selection` selects it.
    - `technician-darwin-arm64` runs when `release_selection` selects it AND `plan.py`'s
      `current_releases` includes it (guaranteeing `release-agent-darwin` built the `.tar.gz`
      in this same CI run with no duplicate build).
    - `commander-darwin-arm64` runs when `release_selection` selects it (signing-readiness only).
    - `commander-ios-arm64` (`apple_deliver_polar`) is true when `release_selection` selects it
      (authorizes the positive marker step in `Required checks`; no CI iOS signing or workflow).

    Uncertainties for unrelated or unmapped paths (such as `apps/macos/` or exporter-only edits)
    are returned as diagnostics and never fabricate signing inputs or break `main` CI.
    """
    if not paths:
        return empty_outputs(), []
    answer = rs.select(root, paths, base=base)
    artifacts = set(answer["artifacts"])
    current_releases = set(answer["current_releases"])
    selected = {
        "apple_sign_station": rs.STATION_DARWIN in artifacts,
        "apple_sign_technician": (
            rs.TECHNICIAN_DARWIN in artifacts and rs.TECHNICIAN_DARWIN in current_releases
        ),
        "apple_sign_commander": rs.COMMANDER_MACOS in artifacts,
        POLAR_OUTPUT_KEY: rs.COMMANDER_IOS in artifacts,
    }
    return selected, list(answer["uncertainties"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("base", nargs="?", help="base commit SHA to diff against HEAD")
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
            event=args.event, ref=args.ref, repository=args.repository, base=args.base
        ):
            outputs, uncertainties = empty_outputs(), []
        else:
            changed = sorted(plan.changed_paths(root, args.base))
            outputs, uncertainties = select_targets(root, changed, base=args.base)

    for note in uncertainties:
        print(f"apple-signing-plan note (non-blocking): {note}", file=sys.stderr)
    for key, value in outputs.items():
        print(f"{key}={json.dumps(value)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
