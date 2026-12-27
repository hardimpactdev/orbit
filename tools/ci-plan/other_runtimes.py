"""Which shipped runtimes a main push changes that the Hub does not deploy.

    python3 tools/ci-plan/other_runtimes.py <base>

Prints `other_runtimes=[...]` for the changes from <base> to HEAD: the artifact IDs of release_selection.py, without
those of the Hub, the Orbit Agent and orbit-dns, whose rollout the Hub knows itself, plus the pinned Chromium runtime.
A change that ships nothing, such as docs or tests, prints an empty list. Whatever cannot be placed adds `uncertain`,
and so does a selection that fails: the list is then never empty.

`linux-deploy-ready` in ci.yml records the list with the push's release plan, and the Hub never credits a merge whose
push has one as deployed (crates/hub-projects/src/github/release/plan.rs).
"""

from __future__ import annotations

import json
from pathlib import Path
import sys

import apple_signing_plan
import plan
import release_selection as rs

CHROMIUM = "chromium-macos-arm64"
UNCERTAIN = "uncertain"
HUB_DEPLOYS = {artifact for artifacts in rs.BINARY_ARTIFACTS.values() for artifact in artifacts}


def other_runtimes(root: Path, paths: list[str], *, base: str) -> list[str]:
    answer = rs.select(root, paths, base=base)
    found = [artifact for artifact in answer["artifacts"] if artifact not in HUB_DEPLOYS]
    if apple_signing_plan.chromium_pin_changed(root, paths, base=base):
        found.append(CHROMIUM)
    if answer["uncertainties"]:
        found.append(UNCERTAIN)
        for note in answer["uncertainties"]:
            print(f"other runtimes note: {note}", file=sys.stderr)
    return found


def main(argv: list[str]) -> int:
    [base] = argv
    try:
        root = Path(plan.run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
        found = other_runtimes(root, sorted(plan.changed_paths(root, base)), base=base)
    except Exception as error:  # Never fail the plan over a list that can say it does not know.
        print(f"other runtimes: selection failed: {error}", file=sys.stderr)
        found = [UNCERTAIN]
    print(f"other_runtimes={json.dumps(found, separators=(',', ':'))}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
