"""The CI verdicts: every selected check job succeeded, and nothing else ran.

    python3 tools/ci-plan/gate.py --checks  # Checks verdict: reads NEEDS, SELECTED, PROVED, EVENT
    python3 tools/ci-plan/gate.py           # Required checks: also HUB_CHANGED, AGENT_CHANGED, DNS_CHANGED,
                                            # BUS_CHANGED, PUBLISH, ADMISSION, SUPERSEDED_BY

NEEDS is `toJSON(needs)` of the judging job. A selected job must report `success`; a failed,
cancelled, skipped or absent selected job fails the gate. A job that was not selected must report
`skipped`; one that ran anyway means the plan and the workflow disagree, which also fails.

`--checks` judges the check jobs only. Publication needs that job (Checks verdict), so nothing is
published before the complete check verdict passes. Required checks judges everything: the check
jobs, Checks verdict itself, Admit main build, and the release jobs. Admission runs for every main
push while publishing is on (PUBLISH, the plan's reading of tools/ci-plan/publishing.json) and says
what the push builds (*_CHANGED); those release jobs must then all succeed and every other one must
be skipped. A push that a newer main commit covers (SUPERSEDED_BY) builds nothing. While publishing
is off they must all be skipped.
"""

from __future__ import annotations

import json
import os
import re
import sys

from surfaces import CHECK_JOBS

RELEASE_JOBS = ("release-binaries", "release-agent-linux-aarch64", "release-agent-darwin", "publish")
APPLE_SIGNING_JOBS = ("apple-signing-inputs",)
VERDICT_JOB = "verdict"
ADMISSION_JOB = "admission"
CANONICAL_REPOSITORY = "hardimpactdev/orbit"
MAIN_REF = "refs/heads/main"
ATTEMPT_RE = re.compile(r"^[1-9][0-9]*$")
COMMIT_RE = re.compile(r"[0-9a-f]{40}")


def verdict(needs, selected, *, proved, event, hub_changed=False, agent_changed=False, dns_changed=False,
            bus_changed=False,
            publish=None, admission="", superseded_by="", sha="",
            ref=MAIN_REF, repo=CANONICAL_REPOSITORY,
            apple_sign_conn_server=False, apple_sign_agent=False, apple_sign_conn=False,
            apple_sign_orbit=False, apple_sign_remote_control=False,
            apple_deliver_polar=False, apple_deliver_chromium=False,
            run_attempt=None, plan_attempt=None, verdict_attempt=None,
            conn_server_attempt=None, agent_attempt=None, conn_attempt=None,
            orbit_attempt=None, remote_control_attempt=None, ios_attempt=None,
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
    if proved and event not in ("push", "merge_group"):
        problems.append(f"a tree proof is only reused by a push or merge_group, not a {event} run")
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
    admission_wanted = event == "push" and ref == MAIN_REF and publish is True
    state = result(ADMISSION_JOB)
    if state != ("success" if admission_wanted else "skipped"):
        problems.append(f"{ADMISSION_JOB}: runs exactly for a main push while publishing is on, "
                        f"but it is {state or 'absent'}")
    elif admission_wanted:
        if admission not in ("admitted", "superseded"):
            problems.append(f"{ADMISSION_JOB}: the push was not admitted and nothing covers it: {admission or 'no decision'}")
        covered = bool(COMMIT_RE.fullmatch(superseded_by)) and superseded_by != sha
        if covered != (admission == "superseded") or (superseded_by and not covered):
            problems.append(f"{ADMISSION_JOB}: {admission or 'no decision'} does not agree with the commit that "
                            f"covers the push: {superseded_by or 'none'}")
        if admission != "admitted" and (hub_changed or agent_changed or dns_changed or bus_changed):
            problems.append(f"{ADMISSION_JOB}: a push that was not admitted builds nothing")
    publishing = (event == "push" and ref == MAIN_REF and (hub_changed or agent_changed or dns_changed or bus_changed)
                  and publish is True)
    for job in RELEASE_JOBS:
        state = result(job)
        if state is None:
            problems.append(f"{job}: absent from the Required checks needs")
            continue
        wanted = publishing and (job not in ("release-agent-linux-aarch64", "release-agent-darwin") or agent_changed)
        if wanted and state != "success":
            problems.append(f"{job}: a main push that changed a binary needs it, but it is {state}")
        elif not wanted and state != "skipped":
            problems.append(f"{job}: runs only for a main push that changed it while publishing is on, "
                            f"but it is {state}")

    canonical_main_push = event == "push" and ref == MAIN_REF and repo == CANONICAL_REPOSITORY
    conn_server_wanted = canonical_main_push and apple_sign_conn_server
    agent_wanted = canonical_main_push and apple_sign_agent and agent_changed and publish is True
    conn_wanted = canonical_main_push and apple_sign_conn
    remote_control_wanted = canonical_main_push and apple_sign_remote_control
    orbit_wanted = canonical_main_push and apple_sign_orbit
    polar_wanted = canonical_main_push and apple_deliver_polar
    chromium_wanted = canonical_main_push and apple_deliver_chromium
    apple_signing_wanted = (conn_server_wanted or agent_wanted or conn_wanted or orbit_wanted
                            or remote_control_wanted or polar_wanted)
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

    # Same-attempt provenance binding: on canonical main pushes affecting Apple signing, Polar,
    # or pinned Chromium runtime delivery, every gate and target verification must have executed
    # in the current run attempt. Unrelated partial reruns ("Re-run failed jobs") fail closed so
    # no prior attempt can be promoted or redispatched; only a full workflow rerun
    # ("Re-run all jobs") restores provenance.
    if (apple_signing_wanted or polar_wanted or chromium_wanted) and run_attempt is not None:
        current = str(run_attempt)
        if not ATTEMPT_RE.fullmatch(current):
            problems.append(f"partial workflow rerun check failed: invalid current run attempt {current!r}")
        else:
            required_attempts = [
                ("plan", plan_attempt),
                (VERDICT_JOB, verdict_attempt),
            ]
            if conn_server_wanted:
                required_attempts.append(("apple-signing-inputs (conn-server)", conn_server_attempt))
            if agent_wanted:
                required_attempts.append(("apple-signing-inputs (agent)", agent_attempt))
            if conn_wanted:
                required_attempts.append(("apple-signing-inputs (conn)", conn_attempt))
            if remote_control_wanted:
                required_attempts.append(("apple-signing-inputs (remote-control)", remote_control_attempt))
            if orbit_wanted:
                required_attempts.append(("apple-signing-inputs (orbit)", orbit_attempt))
            if polar_wanted:
                required_attempts.append(("apple-signing-inputs (ios)", ios_attempt))
            for label, recorded in required_attempts:
                got = "" if recorded is None else str(recorded)
                if got != current:
                    problems.append(
                        f"{label}: partial workflow rerun refused (ran in attempt {got or 'missing'}, "
                        f"current attempt is {current}); same-attempt provenance fails closed so no "
                        f"prior attempt can be promoted or redispatched—run a full workflow rerun "
                        f"('Re-run all jobs') to restore provenance"
                    )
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
        hub_changed=os.environ.get("HUB_CHANGED") == "true",
        agent_changed=os.environ.get("AGENT_CHANGED") == "true",
        dns_changed=os.environ.get("DNS_CHANGED") == "true",
        bus_changed=os.environ.get("BUS_CHANGED") == "true",
        publish={"true": True, "false": False}.get(os.environ.get("PUBLISH", "")),
        admission=os.environ.get("ADMISSION", ""),
        superseded_by=os.environ.get("SUPERSEDED_BY", ""),
        sha=os.environ.get("GITHUB_SHA", ""),
        apple_sign_conn_server=os.environ.get("APPLE_SIGN_CONN_SERVER") == "true",
        apple_sign_agent=os.environ.get("APPLE_SIGN_AGENT") == "true",
        apple_sign_conn=os.environ.get("APPLE_SIGN_CONN") == "true",
        apple_sign_remote_control=os.environ.get("APPLE_SIGN_REMOTE_CONTROL") == "true",
        apple_sign_orbit=os.environ.get("APPLE_SIGN_ORBIT") == "true",
        apple_deliver_polar=os.environ.get("APPLE_DELIVER_POLAR") == "true",
        apple_deliver_chromium=os.environ.get("APPLE_DELIVER_CHROMIUM") == "true",
        run_attempt=os.environ.get("RUN_ATTEMPT", ""),
        plan_attempt=os.environ.get("PLAN_ATTEMPT", ""),
        verdict_attempt=os.environ.get("VERDICT_ATTEMPT", ""),
        conn_server_attempt=os.environ.get("APPLE_SIGNING_CONN_SERVER_ATTEMPT", ""),
        agent_attempt=os.environ.get("APPLE_SIGNING_AGENT_ATTEMPT", ""),
        conn_attempt=os.environ.get("APPLE_SIGNING_CONN_ATTEMPT", ""),
        remote_control_attempt=os.environ.get("APPLE_SIGNING_REMOTE_CONTROL_ATTEMPT", ""),
        orbit_attempt=os.environ.get("APPLE_SIGNING_ORBIT_ATTEMPT", ""),
        ios_attempt=os.environ.get("APPLE_SIGNING_IOS_ATTEMPT", ""),
        checks_only=checks_only,
    )
    for job in sorted(needs):
        print(f"{job}: {needs[job].get('result') if isinstance(needs[job], dict) else needs[job]}")
    for problem in problems:
        print(f"::error::{problem}")
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    partial = [p for p in problems if "partial workflow rerun" in p]
    if summary_path and partial:
        with open(summary_path, "a", encoding="utf-8") as fh:
            fh.write("### Partial Workflow Rerun Refused\n")
            for p in partial:
                fh.write(f"- {p}\n")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
