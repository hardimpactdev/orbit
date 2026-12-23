"""The CI verdicts: every selected check job succeeded, and nothing else ran.

    python3 tools/ci-plan/gate.py --checks  # Checks verdict: reads NEEDS, SELECTED, PROVED, EVENT
    python3 tools/ci-plan/gate.py           # Required checks: also GATEWAY_CHANGED, AGENT_CHANGED, DNS_CHANGED, PUBLISH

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
import re
import sys

from surfaces import CHECK_JOBS

RELEASE_JOBS = ("release-binaries", "release-agent-darwin", "publish")
# The Linux Station's check job: pull requests, merge groups and manual runs only. On a main push
# station-linux.yml builds and publishes the Station, so ci.yml never runs or waits for it there.
STATION_CHECK_JOB = "station-linux"
CONN_SERVER_CHECK_JOB = "conn-server-linux"
APPLE_SIGNING_JOBS = ("apple-signing-inputs",)
VERDICT_JOB = "verdict"
CANONICAL_REPOSITORY = "hardimpactdev/orbit"
MAIN_REF = "refs/heads/main"
ATTEMPT_RE = re.compile(r"^[1-9][0-9]*$")


def verdict(needs, selected, *, proved, event, gateway_changed=False, agent_changed=False, dns_changed=False,
            publish=None,
            ref=MAIN_REF, repo=CANONICAL_REPOSITORY,
            apple_sign_station=False, apple_sign_technician=False, apple_sign_commander=False,
            apple_sign_orbit=False, apple_sign_remote_control=False,
            apple_deliver_polar=False, apple_deliver_chromium=False,
            run_attempt=None, plan_attempt=None, verdict_attempt=None,
            station_attempt=None, technician_attempt=None, commander_attempt=None,
            orbit_attempt=None, remote_control_attempt=None, ios_attempt=None,
            checks_only=False):
    """A list of problems; empty when the run passes."""
    problems = []
    if not isinstance(needs, dict):
        return ["needs is not an object"]
    if not isinstance(selected, list) or not all(isinstance(job, str) for job in selected):
        return ["the plan's selected jobs are not a list of names"]
    # The plan and the needs object must use the same job ID, even on proof reuse.
    server_job = CONN_SERVER_CHECK_JOB if CONN_SERVER_CHECK_JOB in needs else STATION_CHECK_JOB
    if STATION_CHECK_JOB in needs and CONN_SERVER_CHECK_JOB in needs:
        problems.append("both Linux Conn Server job IDs are present")
    check_jobs = [server_job if job == STATION_CHECK_JOB else job for job in CHECK_JOBS]
    unknown = sorted(set(selected) - set(check_jobs))
    if unknown:
        problems.append(f"the plan selected jobs this workflow does not have: {unknown}")

    def result(job):
        entry = needs.get(job)
        return entry.get("result") if isinstance(entry, dict) else None

    if result("plan") != "success":
        problems.append(f"plan: {result('plan') or 'absent'}")
    if event == "push" and server_job in selected:
        problems.append(f"{server_job}: a push never runs it in ci.yml ({server_job}.yml builds main)")
    if proved and event not in ("push", "merge_group"):
        problems.append(f"a tree proof is only reused by a push or merge_group, not a {event} run")
    expected = set() if proved else set(selected)
    for job in check_jobs:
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
    publishing = (event == "push" and ref == MAIN_REF and (gateway_changed or agent_changed or dns_changed)
                  and publish is True)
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

    canonical_main_push = event == "push" and ref == MAIN_REF and repo == CANONICAL_REPOSITORY
    station_wanted = canonical_main_push and apple_sign_station
    technician_wanted = canonical_main_push and apple_sign_technician and agent_changed and publish is True
    commander_wanted = canonical_main_push and apple_sign_commander
    remote_control_wanted = canonical_main_push and apple_sign_remote_control
    orbit_wanted = canonical_main_push and apple_sign_orbit
    polar_wanted = canonical_main_push and apple_deliver_polar
    chromium_wanted = canonical_main_push and apple_deliver_chromium
    apple_signing_wanted = (station_wanted or technician_wanted or commander_wanted or orbit_wanted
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
            if station_wanted:
                required_attempts.append(("apple-signing-inputs (station)", station_attempt))
            if technician_wanted:
                required_attempts.append(("apple-signing-inputs (technician)", technician_attempt))
            if commander_wanted:
                required_attempts.append(("apple-signing-inputs (commander)", commander_attempt))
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
        gateway_changed=os.environ.get("GATEWAY_CHANGED") == "true",
        agent_changed=os.environ.get("AGENT_CHANGED") == "true",
        dns_changed=os.environ.get("DNS_CHANGED") == "true",
        publish={"true": True, "false": False}.get(os.environ.get("PUBLISH", "")),
        apple_sign_station=os.environ.get("APPLE_SIGN_STATION") == "true",
        apple_sign_technician=os.environ.get("APPLE_SIGN_TECHNICIAN") == "true",
        apple_sign_commander=os.environ.get("APPLE_SIGN_COMMANDER") == "true",
        apple_sign_remote_control=os.environ.get("APPLE_SIGN_REMOTE_CONTROL") == "true",
        apple_sign_orbit=os.environ.get("APPLE_SIGN_ORBIT") == "true",
        apple_deliver_polar=os.environ.get("APPLE_DELIVER_POLAR") == "true",
        apple_deliver_chromium=os.environ.get("APPLE_DELIVER_CHROMIUM") == "true",
        run_attempt=os.environ.get("RUN_ATTEMPT", ""),
        plan_attempt=os.environ.get("PLAN_ATTEMPT", ""),
        verdict_attempt=os.environ.get("VERDICT_ATTEMPT", ""),
        station_attempt=os.environ.get("APPLE_SIGNING_STATION_ATTEMPT", ""),
        technician_attempt=os.environ.get("APPLE_SIGNING_TECHNICIAN_ATTEMPT", ""),
        commander_attempt=os.environ.get("APPLE_SIGNING_COMMANDER_ATTEMPT", ""),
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
