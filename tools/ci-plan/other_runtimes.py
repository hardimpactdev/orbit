"""What each commit of a main push changes that has to be deployed.

    python3 tools/ci-plan/other_runtimes.py <base>

Prints `push_commits=[{"sha", "releases", "other_runtimes"}, ...]`: one entry for each first parent from <base>
(exclusive) to HEAD, oldest first. A push has one, a merge-queue batch one per pull request, and each entry compares its
commit with its own first parent, so no pull request answers for another one of its batch.

- `releases`: the Hub, Orbit Agent, orbit-dns and orbit-bus builds it changes, by plan.py.
- `other_runtimes`: the shipped runtimes it changes that the Hub does not deploy. These are the artifact IDs of
  release_selection.py without those of the four builds above, plus the pinned Chromium runtime. A change that ships
  nothing, such as docs or tests, has none. Whatever cannot be placed adds `uncertain`.

A commit whose plan fails needs everything: it never passes for one that needs nothing. `linux-deploy-ready` in ci.yml
records the list, and the Hub reads there what each merge still waits for
(crates/hub-projects/src/github/release/plan.rs).
"""

from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import sys
import tempfile

import apple_signing_plan
import github
import plan
import release_selection as rs

CHROMIUM = "chromium-macos-arm64"
UNCERTAIN = "uncertain"
HUB_DEPLOYS = {artifact for artifacts in rs.BINARY_ARTIFACTS.values() for artifact in artifacts}


def note(text):
    print(f"push commits note: {text}", file=sys.stderr)


def other_runtimes(root: Path, paths: list[str], *, base: str) -> list[str]:
    answer = rs.select(root, paths, base=base)
    found = [artifact for artifact in answer["artifacts"] if artifact not in HUB_DEPLOYS]
    if apple_signing_plan.chromium_pin_changed(root, paths, base=base):
        found.append(CHROMIUM)
    if answer["uncertainties"]:
        found.append(UNCERTAIN)
        for uncertainty in answer["uncertainties"]:
            note(uncertainty)
    return found


def needs_everything(sha: str) -> dict:
    return {"sha": sha, "releases": list(plan.BINARIES), "other_runtimes": [UNCERTAIN]}


@contextlib.contextmanager
def tree(root: Path, sha: str, head: str):
    """A checkout of `sha`: the planners read the tree and compare its HEAD. The run's own for `head`."""
    if sha == head:
        yield root
        return
    with tempfile.TemporaryDirectory() as folder:
        checkout = Path(folder).resolve() / "commit"
        plan.run("git", "worktree", "add", "--detach", str(checkout), sha, cwd=root)
        try:
            yield checkout
        finally:
            plan.run("git", "worktree", "remove", "--force", str(checkout), cwd=root)


def entry(root: Path, parent: str, sha: str, head: str) -> dict:
    """What `sha` changes since `parent`."""
    try:
        with tree(root, sha, head) as checkout:
            paths = plan.changed_paths(checkout, parent)
            releases = plan.releases_only(checkout, paths, parent)
            try:
                other = other_runtimes(checkout, sorted(paths), base=parent)
            except Exception as error:
                note(f"{sha}: selection failed: {error}")
                other = [UNCERTAIN]
            return {"sha": sha, "releases": releases, "other_runtimes": other}
    except Exception as error:  # Never fail the plan over a list that can say it does not know.
        note(f"{sha}: plan failed: {error}")
        return needs_everything(sha)


def push_commits(root: Path, base: str, releases: list[str]) -> list[dict]:
    """The entries of the push from `base` to HEAD, whose own plan as a whole selected `releases`."""
    head = plan.run("git", "rev-parse", "HEAD", cwd=root).decode().strip()
    try:
        shas = plan.run("git", "rev-list", "--first-parent", "--reverse", f"{base}..{head}", cwd=root).decode().split()
        if not shas or plan.run("git", "rev-parse", f"{shas[0]}^1", cwd=root).decode().strip() != base:
            raise ValueError(f"{base} is not a first parent of {head}")
    except Exception as error:
        # The Hub takes no plan that leaves out a commit of its push, so this counts as none unless HEAD is alone.
        note(f"no first-parent history: {error}")
        return [needs_everything(head)]
    if len(shas) > github.MAX_BATCH_STEPS:
        note(f"{len(shas)} commits are more than a merge queue batch")
        return [needs_everything(sha) for sha in shas]
    entries = [entry(root, parent, sha, head) for parent, sha in zip([base, *shas], shas)]
    # The whole push never needs more than its commits say together.
    claimed = {release for commit in entries for release in commit["releases"]}
    entries[-1]["releases"] += [release for release in releases if release not in claimed]
    return entries


def main(argv: list[str]) -> int:
    [base] = argv
    root = Path(plan.run("git", "rev-parse", "--show-toplevel").decode().strip()).resolve()
    entries = push_commits(root, base, json.loads(os.environ["CHANGED_RELEASES"]))
    print(f"push_commits={json.dumps(entries, separators=(',', ':'))}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
