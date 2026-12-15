"""The CI verdicts: every selected check job succeeded, and nothing else ran.

    python3 tools/ci-plan/gate.py --checks  # Checks verdict: reads NEEDS, SELECTED, PROVED, EVENT
    python3 tools/ci-plan/gate.py           # Required checks: also GATEWAY_CHANGED, AGENT_CHANGED, PUBLISH

NEEDS is `toJSON(needs)` of the judging job. A selected job must report `success`; a failed,
cancelled, skipped or absent selected job fails the gate. A job that was not selected must report
`skipped`; one that ran anyway means the plan and the workflow disagree, which also fails.

`--checks` judges the check jobs only. The release jobs need that job (Checks verdict), so
nothing is built for release before the complete check verdict passes. Required checks judges
everything: the check jobs, Checks verdict itself, and the release jobs, which run only for a
main push that changed a binary while publishing is on (PUBLISH, the plan's reading of
tools/ci-plan/publishing.json) and then must all succeed. While it is off they must be skipped.
"""

from __future__ import annotations

import json
import os
import sys

from surfaces import CHECK_JOBS

RELEASE_JOBS = ("release-binaries", "release-agent-darwin", "publish")
APPLE_SIGNING_JOBS = ("apple-signing-inputs",)
VERDICT_JOB = "verdict"
CANONICAL_REPOSITORY = "hardimpactdev/orbit"
MAIN_REF = "refs/heads/main"


def verdict(needs, selected, *, proved, event, gateway_changed=False, agent_changed=False, publish=None,
            ref=MAIN_REF, repo=CANONICAL_REPOSITORY,
            apple_sign_station=False, apple_sign_technician=False, apple_sign_commander=False,
            checks_only=False):
    """A list of problems; empty when the run passes."""
    problems = []
    if not isinstance(needs, dict):
        return ["needs is not an object"]
    if not isinstance(selected, list) or not all(isinstance(job, str) for job in selected):
        return ["the plan's selected jobs are not a list of names"]
    unknown = sorted(set(selected) - set(CHECK_JOBS))
    if unknown:
        problems.append(f"the plan selected jobs this workflow does not have: {unknown}")

    def result(job):
        entry = needs.get(job)
        return entry.get("result") if isinstance(entry, dict) else None

    if result("plan") != "success":
        problems.append(f"plan: {result('plan') or 'absent'}")
    if proved and event != "push":
        problems.append(f"a tree proof is only reused by a push, not a {event} run")
    expected = set() if proved else set(selected)
    for job in CHECK_JOBS:
        state = result(job)
        if state is None:
            problems.append(f"{job}: absent from the Required checks needs")
        elif job in expected and state != "success":
            problems.append(f"{job}: selected but {state}")
        elif job not in expected and state != "skipped":
            problems.append(f"{job}: not selected but {state}")

    if checks_only:
        return problems
    if result(VERDICT_JOB) != "success":
        problems.append(f"{VERDICT_JOB}: {result(VERDICT_JOB) or 'absent'}")

    if publish is not True and publish is not False:
        problems.append(f"the plan's publish switch is not true or false: {publish!r}")
    publishing = event == "push" and ref == MAIN_REF and (gateway_changed or agent_changed) and publish is True
    for job in RELEASE_JOBS:
        state = result(job)
        if state is None:
            problems.append(f"{job}: absent from the Required checks needs")
            continue
        wanted = publishing and (job != "release-agent-darwin" or agent_changed)
        if wanted and state != "success":
            problems.append(f"{job}: a main push that changed a binary needs it, but it is {state}")
        elif not wanted and state != "skipped":
            problems.append(f"{job}: runs only for a main push that changed it while publishing is on, "
                            f"but it is {state}")

    apple_signing_wanted = (
        event == "push"
        and ref == MAIN_REF
        and repo == CANONICAL_REPOSITORY
        and (
            apple_sign_station
            or (apple_sign_technician and agent_changed and publish is True)
            or apple_sign_commander
        )
    )
    for job in APPLE_SIGNING_JOBS:
        state = result(job)
        if state is None:
            problems.append(f"{job}: absent from the Required checks needs")
            continue
        if apple_signing_wanted and state != "success":
            problems.append(f"{job}: a main push on {CANONICAL_REPOSITORY} affecting a Mac target needs it, "
                            f"but it is {state}")
        elif not apple_signing_wanted and state != "skipped":
            problems.append(f"{job}: runs only for a main push on {CANONICAL_REPOSITORY} affecting a Mac target, "
                            f"but it is {state}")
    return problems


def main(argv=None):
    checks_only = (argv if argv is not None else sys.argv[1:]) == ["--checks"]
    if (argv if argv is not None else sys.argv[1:]) not in ([], ["--checks"]):
        print("usage: gate.py [--checks]", file=sys.stderr)
        return 2
    try:
        needs = json.loads(os.environ["NEEDS"])
        selected = json.loads(os.environ.get("SELECTED") or "null")
    except (KeyError, json.JSONDecodeError) as error:
        print(f"Required checks: unreadable input: {error}", file=sys.stderr)
        return 1
    problems = verdict(
        needs, selected,
        proved=os.environ.get("PROVED") == "true",
        event=os.environ.get("EVENT", ""),
        ref=os.environ.get("REF", MAIN_REF),
        repo=os.environ.get("REPO", CANONICAL_REPOSITORY),
        gateway_changed=os.environ.get("GATEWAY_CHANGED") == "true",
        agent_changed=os.environ.get("AGENT_CHANGED") == "true",
        publish={"true": True, "false": False}.get(os.environ.get("PUBLISH", "")),
        apple_sign_station=os.environ.get("APPLE_SIGN_STATION") == "true",
        apple_sign_technician=os.environ.get("APPLE_SIGN_TECHNICIAN") == "true",
        apple_sign_commander=os.environ.get("APPLE_SIGN_COMMANDER") == "true",
        checks_only=checks_only,
    )
    for job in sorted(needs):
        print(f"{job}: {needs[job].get('result') if isinstance(needs[job], dict) else needs[job]}")
    for problem in problems:
        print(f"::error::{problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
