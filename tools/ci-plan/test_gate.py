import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

import gate
from gate import ADMISSION_JOB, APPLE_SIGNING_JOBS, RELEASE_JOBS, VERDICT_JOB
from surfaces import CHECK_JOBS

HERE = Path(__file__).resolve().parent


def needs(selected, *, releases=(), apple_signing=(), **overrides):
    """Results as GitHub reports them when the workflow follows the plan."""
    out = {"plan": {"result": "success", "outputs": {}}}
    for job in CHECK_JOBS:
        out[job] = {"result": "success" if job in selected else "skipped", "outputs": {}}
    out[VERDICT_JOB] = {"result": "success", "outputs": {}}
    for job in RELEASE_JOBS:
        out[job] = {"result": "success" if job in releases else "skipped", "outputs": {}}
    for job in APPLE_SIGNING_JOBS:
        out[job] = {"result": "success" if job in apple_signing else "skipped", "outputs": {}}
    for job, result in overrides.items():
        job = job.replace("_", "-")
        if result is None:
            del out[job]
        else:
            out[job] = {"result": result, "outputs": {}}
    return out


def admitted(results, *, event, publish, ref="refs/heads/main"):
    """`results` with Admit main build as GitHub reports it, unless the test already says how it ended."""
    runs = event == "push" and ref == "refs/heads/main" and publish is True
    return {ADMISSION_JOB: {"result": "success" if runs else "skipped", "outputs": {}}, **results}


def verdict(results, selected, *, event, publish=None, ref="refs/heads/main", admission="admitted", **options):
    """gate.verdict for a push that was admitted, unless the test says otherwise."""
    if not options.get("checks_only"):
        results = admitted(results, event=event, publish=publish, ref=ref)
    return gate.verdict(results, selected, event=event, publish=publish, ref=ref, admission=admission, **options)


def check(results, selected, *, proved=False, event="pull_request", hub=False, agent=False, dns=False, bus=False,
          publish=True, ref="refs/heads/main", repo="hardimpactdev/orbit",
          conn_server=False, agent_signing=False, conn=False, orbit=False, polar=False, **admission):
    """The release mechanics after a reviewed opt-in, unless `publish` says otherwise."""
    return verdict(results, selected, proved=proved, event=event, ref=ref, repo=repo,
                   hub_changed=hub, agent_changed=agent, dns_changed=dns, bus_changed=bus, publish=publish,
                   apple_sign_conn_server=conn_server, apple_sign_agent=agent_signing,
                   apple_sign_conn=conn, apple_sign_orbit=orbit,
                   apple_deliver_polar=polar, **admission)


def checks_only(results, selected, *, proved=False, event="pull_request"):
    """What Checks verdict sees: no release job, no Apple signing job and no verdict job in its needs."""
    results = {job: entry for job, entry in results.items()
               if job not in RELEASE_JOBS and job not in APPLE_SIGNING_JOBS and job != VERDICT_JOB}
    return verdict(results, selected, proved=proved, event=event, checks_only=True)


CONN = ["conn-gpui", "conn-server-checks", "conn-server-ci", "conn-checks", "conn-ios"]


class GateTests(unittest.TestCase):
    def test_remote_control_requires_verification_in_the_current_attempt(self):
        selected = ["remote-control"]
        options = dict(proved=False, event="push", publish=True, apple_sign_remote_control=True,
                       run_attempt="2", plan_attempt="2", verdict_attempt="2")
        ok = needs(selected, apple_signing=APPLE_SIGNING_JOBS)
        self.assertEqual(verdict(ok, selected, remote_control_attempt="2", **options), [])
        self.assertTrue(verdict(needs(selected), selected, remote_control_attempt="2", **options))
        for attempt in (None, "1"):
            errors = verdict(ok, selected, remote_control_attempt=attempt, **options)
            self.assertTrue(any("remote-control" in error for error in errors))
        self.assertEqual(check(needs(selected), selected), [])

    def test_every_selected_job_passing_passes(self):
        selected = ["rust", "docs", *CONN]
        self.assertEqual(check(needs(selected), selected), [])

    def test_a_selected_conn_job_that_fails_cancels_skips_or_is_missing_fails(self):
        selected = ["rust", *CONN]
        for job in CONN:
            for result in ("failure", "cancelled", "skipped", None):
                with self.subTest(job=job, result=result):
                    problems = check(needs(selected, **{job: result}), selected)
                    self.assertEqual(len(problems), 1, problems)
                    self.assertIn(job, problems[0])

    def test_an_unselected_job_that_ran_fails(self):
        for result in ("success", "failure", "cancelled"):
            with self.subTest(result=result):
                problems = check(needs(["rust"], conn_server_checks=result), ["rust"])
                self.assertEqual(problems, [f"conn-server-checks: not selected but {result}"])

    def test_a_failed_or_missing_plan_fails(self):
        for result in ("failure", "cancelled", None):
            with self.subTest(result=result):
                self.assertTrue(check(needs([], plan=result), []))

    def test_malformed_or_unknown_selection_fails(self):
        self.assertTrue(check(needs([]), None))
        self.assertTrue(check(needs([]), "rust"))
        self.assertTrue(check(needs(["rust"]), ["rust", "conn-watch"]))

    def test_orbit_only_merge_publishes_only_its_binaries(self):
        selected = ["rust", "nats"]
        results = needs(selected, releases=("release-binaries", "publish"))
        self.assertEqual(check(results, selected, event="push", hub=True), [])
        # The agent changed: the macOS agent build is required as well.
        self.assertTrue(check(results, selected, event="push", agent=True))
        results = needs(selected, releases=RELEASE_JOBS)
        self.assertEqual(check(results, selected, event="push", agent=True), [])
        # A publish that did not run fails the push.
        results = needs(selected, releases=("release-binaries",))
        self.assertTrue(check(results, selected, event="push", hub=True))

    def test_a_dns_only_merge_publishes_linux_without_the_macos_agent(self):
        selected = ["rust", "rust-clippy"]
        linux = needs(selected, releases=("release-binaries", "publish"))
        self.assertEqual(check(linux, selected, event="push", dns=True), [])
        # orbit-dns has no ARM64 or Darwin build: either agent-only build running anyway fails the push.
        self.assertEqual(check(needs(selected, releases=RELEASE_JOBS), selected, event="push", dns=True),
                         ["release-agent-linux-aarch64: runs only for a main push that changed it while publishing "
                          "is on, but it is success",
                          "release-agent-darwin: runs only for a main push that changed it while publishing is on, "
                          "but it is success"])
        # A DNS change must build and publish, and it publishes nothing with publishing off.
        self.assertTrue(check(needs(selected), selected, event="push", dns=True))
        self.assertTrue(check(needs(selected, releases=("release-binaries",)), selected, event="push", dns=True))
        self.assertEqual(check(needs(selected), selected, event="push", dns=True, publish=False), [])
        # With the agent as well, the macOS agent build is required again.
        self.assertTrue(check(linux, selected, event="push", dns=True, agent=True))
        self.assertTrue(check(linux, selected, event="pull_request", dns=True))
        env = {**os.environ, "NEEDS": json.dumps(admitted(linux, event="push", publish=True)),
               "SELECTED": json.dumps(selected), "EVENT": "push", "ADMISSION": "admitted",
               "REF": "refs/heads/main", "PUBLISH": "true", "DNS_CHANGED": "true"}
        self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py")], env=env,
                                        capture_output=True).returncode, 0)
        env["DNS_CHANGED"] = "false"
        self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py")], env=env,
                                        capture_output=True).returncode, 1)

    def test_a_bus_only_merge_publishes_linux_without_the_macos_agent(self):
        selected = ["rust", "rust-clippy"]
        linux = needs(selected, releases=("release-binaries", "publish"))
        self.assertEqual(check(linux, selected, event="push", bus=True), [])
        self.assertTrue(check(needs(selected, releases=RELEASE_JOBS), selected, event="push", bus=True))
        self.assertTrue(check(needs(selected), selected, event="push", bus=True))
        self.assertEqual(check(needs(selected), selected, event="push", bus=True, publish=False), [])
        for changed, code in (("true", 0), ("false", 1)):
            env = {**os.environ, "NEEDS": json.dumps(admitted(linux, event="push", publish=True)),
                   "SELECTED": json.dumps(selected), "EVENT": "push", "ADMISSION": "admitted",
                   "REF": "refs/heads/main", "PUBLISH": "true", "BUS_CHANGED": changed}
            self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py")], env=env,
                                            capture_output=True).returncode, code)

    def test_docs_and_conn_only_changes_never_release(self):
        for selected in (["docs"], ["conn-checks"], CONN):
            with self.subTest(selected=selected):
                self.assertEqual(check(needs(selected), selected, event="push"), [])
                results = needs(selected, releases=("release-binaries", "publish"))
                self.assertTrue(check(results, selected, event="push"))

    def test_pull_requests_and_merge_groups_never_release(self):
        for event in ("pull_request", "merge_group", "workflow_dispatch"):
            with self.subTest(event=event):
                results = needs(["rust"], releases=("release-binaries", "publish"))
                self.assertTrue(check(results, ["rust"], event=event, hub=True))

    def test_a_proved_push_expects_the_checks_skipped_and_still_publishes(self):
        selected = ["rust", *CONN]
        results = needs([], releases=("release-binaries", "publish"))
        self.assertEqual(check(results, selected, proved=True, event="push", hub=True), [])
        # Checks that ran anyway mean the proof and the workflow disagree.
        self.assertTrue(check(needs(selected, releases=("release-binaries", "publish")),
                              selected, proved=True, event="push", hub=True))
        # Only a push or merge_group reuses a proof; pull_request and workflow_dispatch never do.
        self.assertEqual(check(needs([]), selected, proved=True, event="merge_group"), [])
        self.assertTrue(check(needs([]), selected, proved=True, event="pull_request"))
        self.assertTrue(check(needs([]), selected, proved=True, event="workflow_dispatch"))

    def test_publishing_off_expects_every_release_job_skipped_on_a_main_push(self):
        selected = ["rust", *CONN]
        # The import as a main push: both binaries changed, publishing off (publishing.json).
        quiet = needs(selected)
        self.assertEqual(check(quiet, selected, event="push", hub=True, agent=True, publish=False), [])
        for job in RELEASE_JOBS:
            with self.subTest(job=job):
                ran = needs(selected, releases=(job,))
                problems = check(ran, selected, event="push", hub=True, agent=True, publish=False)
                self.assertEqual(problems, [f"{job}: runs only for a main push that changed it while "
                                            "publishing is on, but it is success"])
        # A selected check that did not pass still fails: no false green from skipped releases.
        self.assertTrue(check(needs(selected, rust="skipped"), selected, event="push", hub=True,
                              publish=False))
        # After the reviewed opt-in the same push must run and pass every release job.
        self.assertTrue(check(quiet, selected, event="push", hub=True, agent=True, publish=True))
        full = needs(selected, releases=RELEASE_JOBS)
        self.assertEqual(check(full, selected, event="push", hub=True, agent=True, publish=True), [])

    def test_an_unreadable_publish_switch_fails(self):
        for publish in (None, "true", "false", 1):
            with self.subTest(publish=publish):
                self.assertIn(f"the plan's publish switch is not true or false: {publish!r}",
                              check(needs(["rust"]), ["rust"], publish=publish))

    def test_optional_dispatch_checks_everything_and_publishes_nothing(self):
        selected = list(CHECK_JOBS)
        self.assertEqual(check(needs(selected), selected, event="workflow_dispatch", hub=True, agent=True), [])

    def test_conn_ios_is_a_check_job_that_must_pass_when_selected(self):
        self.assertIn("conn-ios", CHECK_JOBS)
        selected = ["conn-ios"]
        self.assertEqual(check(needs(selected), selected), [])
        self.assertEqual(checks_only(needs(selected), selected), [])
        for result in ("failure", "cancelled", "skipped", None):
            with self.subTest(result=result):
                self.assertTrue(checks_only(needs(selected, conn_ios=result), selected))
                self.assertTrue(check(needs(selected, conn_ios=result), selected))
        # An iOS-only plan that selected nothing would pass an empty gate; the selector refuses
        # it (test_surfaces), and the gate fails conn-ios running unselected.
        self.assertEqual(checks_only(needs([], conn_ios="success"), []),
                         ["conn-ios: not selected but success"])

    def test_checks_verdict_ignores_release_jobs_and_required_checks_needs_it(self):
        selected = ["rust"]
        self.assertEqual(checks_only(needs(selected), selected, event="push"), [])
        self.assertTrue(checks_only(needs(selected, rust="cancelled"), selected))
        # A selected job that was skipped (the old release condition let it through) fails it.
        self.assertTrue(checks_only(needs(selected, rust="skipped"), selected))
        for result in ("failure", "cancelled", "skipped", None):
            with self.subTest(result=result):
                problems = check(needs(selected, verdict=result), selected)
                self.assertEqual(problems, [f"verdict: {result or 'absent'}"])

    def test_the_release_jobs_need_the_verdict_and_the_verdict_needs_no_release_job(self):
        import yaml
        workflow = yaml.safe_load((HERE.parents[1] / ".github/workflows/ci.yml").read_text())
        self.assertEqual(workflow.get("permissions"), {"contents": "read"})
        jobs = workflow["jobs"]
        self.assertEqual(set(jobs[VERDICT_JOB]["needs"]), {"plan", *CHECK_JOBS})
        self.assertIn("gate.py --checks", jobs[VERDICT_JOB]["steps"][-1]["run"])
        parallel_builds = {"release-binaries", "release-agent-linux-aarch64", "release-agent-darwin"}
        for job in RELEASE_JOBS:
            with self.subTest(job):
                if job in parallel_builds:
                    # Speculative read-only release builds overlap with checks via `plan` and
                    # inherit workflow-level `contents: read`; publication stays gated on `verdict`.
                    # Only an admitted push builds, and admission waits for no check of its own.
                    self.assertEqual(jobs[job]["needs"], ["plan", ADMISSION_JOB])
                    self.assertEqual(jobs[ADMISSION_JOB]["needs"], ["plan"])
                    self.assertIsNone(jobs[job].get("permissions"))
                else:
                    self.assertIn(VERDICT_JOB, jobs[job]["needs"])
                    self.assertIn("needs.verdict.result == 'success'", jobs[job]["if"])
                self.assertIn("github.event_name == 'push'", jobs[job]["if"])
                self.assertIn("refs/heads/main", jobs[job]["if"])
                self.assertIn("_changed == 'true'", jobs[job]["if"])
                self.assertIn("needs.admission.result == 'success'", jobs[job]["if"])
                self.assertNotIn("needs.plan.outputs.agent_changed", jobs[job]["if"])
                # Release jobs read no check job's result themselves: the verdict decides.
                self.assertFalse(set(jobs[job]["needs"]) & set(CHECK_JOBS))

    def test_a_superseded_push_passes_without_a_build_and_only_when_a_newer_commit_covers_it(self):
        selected, own, newer = ["rust"], "a" * 40, "b" * 40
        covered = dict(event="push", admission="superseded", superseded_by=newer, sha=own)
        self.assertEqual(check(needs(selected), selected, **covered), [])
        # Its own checks still decide, and its other Apple inputs still have to be built.
        self.assertTrue(check(needs(selected, rust="failure"), selected, **covered))
        self.assertTrue(check(needs(selected, verdict="failure"), selected, **covered))
        self.assertTrue(check(needs(selected), selected, conn=True, **covered))
        self.assertEqual(check(needs(selected, apple_signing=APPLE_SIGNING_JOBS), selected, conn=True, **covered), [])
        # It builds nothing, whatever ran or was planned.
        for job in RELEASE_JOBS:
            self.assertTrue(check(needs(selected, releases=(job,)), selected, **covered), job)
        for changed in ("hub", "agent", "dns", "bus"):
            self.assertTrue(check(needs(selected, releases=RELEASE_JOBS), selected, **covered, **{changed: True}), changed)
        # No decision, a refusal, or a claim without a real other commit is no reason to build nothing.
        for admission, superseded_by in (("", ""), ("refused", ""), ("superseded", ""), ("superseded", own),
                                         ("superseded", "main"), ("superseded", newer + "\n"), ("admitted", newer),
                                         ("admitted", "main"), ("later", newer)):
            with self.subTest(admission=admission, superseded_by=superseded_by):
                self.assertTrue(check(needs(selected), selected, event="push", sha=own, admission=admission,
                                      superseded_by=superseded_by))
        # The admission job itself must have run exactly on a main push with publishing on.
        for result in ("failure", "cancelled", "skipped", None):
            with self.subTest(result=result):
                results = admitted(needs(selected), event="push", publish=True)
                results = {**results, ADMISSION_JOB: {"result": result}}
                self.assertTrue(check(results, selected, event="push"))
        ran = {**needs(selected), ADMISSION_JOB: {"result": "success"}}
        self.assertTrue(check(ran, selected, event="pull_request"))
        self.assertTrue(check(ran, selected, event="push", publish=False))
        # Required checks reads all of it from the admission job.
        env = {**os.environ, "NEEDS": json.dumps(admitted(needs(selected), event="push", publish=True)),
               "SELECTED": json.dumps(selected), "EVENT": "push", "PUBLISH": "true", "GITHUB_SHA": own}
        for extra, code in (({"ADMISSION": "superseded", "SUPERSEDED_BY": newer}, 0),
                            ({"ADMISSION": "superseded", "SUPERSEDED_BY": own}, 1), ({}, 1)):
            self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py")], env=env | extra,
                                            capture_output=True).returncode, code, extra)

    def test_the_command_reads_github_json(self):
        selected = ["rust", "conn-checks"]
        env = {**os.environ, "NEEDS": json.dumps(needs(selected, conn_checks="cancelled")),
               "SELECTED": json.dumps(selected), "EVENT": "pull_request", "PUBLISH": "false"}
        run = subprocess.run([sys.executable, str(HERE / "gate.py")], env=env, capture_output=True, text=True)
        self.assertEqual(run.returncode, 1)
        self.assertIn("::error::conn-checks: selected but cancelled", run.stdout)
        env["NEEDS"] = json.dumps(admitted(needs(selected), event="pull_request", publish=False))
        self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py")], env=env,
                                        capture_output=True).returncode, 0)
        # Required checks refuses a run whose plan gave no publish switch.
        missing = {key: value for key, value in env.items() if key != "PUBLISH"}
        run = subprocess.run([sys.executable, str(HERE / "gate.py")], env=missing, capture_output=True, text=True)
        self.assertEqual(run.returncode, 1)
        self.assertIn("publish switch is not true or false", run.stdout)
        # --checks reads the same input without release or Apple signing jobs.
        checks = {job: entry for job, entry in needs(selected, conn_checks="cancelled").items()
                  if job not in RELEASE_JOBS and job not in APPLE_SIGNING_JOBS and job != VERDICT_JOB}
        env["NEEDS"] = json.dumps(checks)
        run = subprocess.run([sys.executable, str(HERE / "gate.py"), "--checks"], env=env,
                             capture_output=True, text=True)
        self.assertEqual(run.returncode, 1)
        self.assertIn("::error::conn-checks: selected but cancelled", run.stdout)
        self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py"), "--bogus"], env=env,
                                        capture_output=True).returncode, 2)
        env["NEEDS"] = "not json"
        self.assertEqual(subprocess.run([sys.executable, str(HERE / "gate.py")], env=env,
                                        capture_output=True).returncode, 1)

    def test_apple_signing_inputs_runs_only_on_canonical_main_push_for_affected_targets(self):
        selected = ["conn-server-checks", "conn-server-ci"]
        # Conn Server affected on canonical main push -> apple-signing-inputs required.
        ok = needs(selected, apple_signing=APPLE_SIGNING_JOBS)
        self.assertEqual(check(ok, selected, event="push", conn_server=True), [])
        for bad in ("skipped", "failure", "cancelled", None):
            with self.subTest(bad=bad):
                self.assertTrue(check(needs(selected, apple_signing_inputs=bad), selected, event="push", conn_server=True))
        # Orbit Agent affected requires agent_changed and publish=True.
        tech_ok = needs(["rust"], releases=RELEASE_JOBS, apple_signing=APPLE_SIGNING_JOBS)
        self.assertEqual(check(tech_ok, ["rust"], event="push", agent=True, agent_signing=True, publish=True), [])
        self.assertEqual(check(needs(["rust"]), ["rust"], event="push", agent=True, agent_signing=True, publish=False), [])
        self.assertTrue(check(needs(["rust"], apple_signing=APPLE_SIGNING_JOBS), ["rust"],
                              event="push", agent=True, agent_signing=True, publish=False))
        # Conn affected on canonical main push -> apple-signing-inputs required.
        self.assertEqual(check(needs(["conn-gpui"], apple_signing=APPLE_SIGNING_JOBS), ["conn-gpui"],
                               event="push", conn=True), [])
        # Orbit.app affected on canonical main push -> apple-signing-inputs required.
        self.assertEqual(check(needs(["macos-ipc"], apple_signing=APPLE_SIGNING_JOBS), ["macos-ipc"],
                               event="push", orbit=True), [])
        self.assertTrue(check(needs(["macos-ipc"]), ["macos-ipc"], event="push", orbit=True))
        # Conn iOS (Polar) affected on canonical main push -> apple-signing-inputs required.
        self.assertEqual(check(needs(["conn-ios"], apple_signing=APPLE_SIGNING_JOBS), ["conn-ios"],
                               event="push", polar=True), [])
        self.assertTrue(check(needs(["conn-ios"]), ["conn-ios"], event="push", polar=True))
        # PR, merge_group, workflow_dispatch, non-main branch, tag, or fork repo -> must be skipped.
        for event, ref, repo in (
            ("pull_request", "refs/pull/1/merge", "hardimpactdev/orbit"),
            ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1", "hardimpactdev/orbit"),
            ("workflow_dispatch", "refs/heads/main", "hardimpactdev/orbit"),
            ("push", "refs/heads/feature", "hardimpactdev/orbit"),
            ("push", "refs/tags/conn-server-v0.7.7", "hardimpactdev/orbit"),
            ("push", "refs/heads/main", "fork/orbit"),
        ):
            with self.subTest(event=event, ref=ref, repo=repo):
                self.assertEqual(check(needs(selected), selected, event=event, ref=ref, repo=repo, conn_server=True), [])
                self.assertTrue(check(ok, selected, event=event, ref=ref, repo=repo, conn_server=True))

    def test_partial_rerun_fails_closed_with_actionable_message_and_full_rerun_passes(self):
        import tempfile

        selected = ["rust"]
        ok_conn_server = needs(selected, apple_signing=APPLE_SIGNING_JOBS)
        # Full rerun on attempt 2 where plan, verdict, and Conn Server all ran in attempt 2 passes.
        self.assertEqual(
            verdict(
                ok_conn_server, selected, proved=False, event="push", publish=True,
                apple_sign_conn_server=True,
                run_attempt="2", plan_attempt="2", verdict_attempt="2", conn_server_attempt="2",
            ),
            [],
        )
        # Unrelated partial rerun (any upstream stayed on attempt 1 while Required checks is attempt 2) fails closed.
        for field_name in ("plan_attempt", "verdict_attempt", "conn_server_attempt"):
            with self.subTest(partial_conn_server=field_name):
                kwargs = dict(run_attempt="2", plan_attempt="2", verdict_attempt="2", conn_server_attempt="2")
                kwargs[field_name] = "1"
                problems = verdict(
                    ok_conn_server, selected, proved=False, event="push", publish=True,
                    apple_sign_conn_server=True, **kwargs,
                )
                self.assertEqual(len(problems), 1, problems)
                self.assertIn("partial workflow rerun", problems[0])
                self.assertIn("Re-run all jobs", problems[0])

        # Orbit Agent + Conn partial rerun checks.
        ok_agent = needs(selected, releases=RELEASE_JOBS, apple_signing=APPLE_SIGNING_JOBS)
        self.assertEqual(
            verdict(
                ok_agent, selected, proved=False, event="push", agent_changed=True, publish=True,
                apple_sign_agent=True, apple_sign_conn=True,
                run_attempt="2", plan_attempt="2", verdict_attempt="2",
                agent_attempt="2", conn_attempt="2",
            ),
            [],
        )
        problems = verdict(
            ok_agent, selected, proved=False, event="push", agent_changed=True, publish=True,
            apple_sign_agent=True, apple_sign_conn=True,
            run_attempt="2", plan_attempt="2", verdict_attempt="2",
            agent_attempt="1", conn_attempt="2",
        )
        self.assertTrue(any("(agent)" in p and "Re-run all jobs" in p for p in problems), problems)

        # Orbit partial rerun check.
        ok_orbit = needs(["macos-ipc"], apple_signing=APPLE_SIGNING_JOBS)
        self.assertEqual(
            verdict(
                ok_orbit, ["macos-ipc"], proved=False, event="push", publish=True,
                apple_sign_orbit=True,
                run_attempt="2", plan_attempt="2", verdict_attempt="2", orbit_attempt="2",
            ),
            [],
        )
        orbit_problems = verdict(
            ok_orbit, ["macos-ipc"], proved=False, event="push", publish=True,
            apple_sign_orbit=True,
            run_attempt="2", plan_attempt="2", verdict_attempt="2", orbit_attempt="1",
        )
        self.assertTrue(any("orbit" in p and "Re-run all jobs" in p for p in orbit_problems), orbit_problems)

        # Polar (iOS) signing input unrelated partial rerun fails closed; full rerun passes.
        ok_polar = needs(selected, apple_signing=APPLE_SIGNING_JOBS)
        self.assertEqual(
            verdict(
                ok_polar, selected, proved=False, event="push", publish=True,
                apple_deliver_polar=True, run_attempt="2", plan_attempt="2", verdict_attempt="2",
                ios_attempt="2",
            ),
            [],
        )
        polar_problems = verdict(
            ok_polar, selected, proved=False, event="push", publish=True,
            apple_deliver_polar=True, run_attempt="2", plan_attempt="1", verdict_attempt="1",
            ios_attempt="1",
        )
        self.assertEqual(len(polar_problems), 3, polar_problems)
        self.assertTrue(all("Re-run all jobs" in p for p in polar_problems))

        # Pinned Chromium runtime partial rerun fails closed; full rerun passes.
        ok_chromium = needs(selected)
        self.assertEqual(
            verdict(
                ok_chromium, selected, proved=False, event="push", publish=True,
                apple_deliver_chromium=True, run_attempt="2", plan_attempt="2", verdict_attempt="2",
            ),
            [],
        )
        chromium_problems = verdict(
            ok_chromium, selected, proved=False, event="push", publish=True,
            apple_deliver_chromium=True, run_attempt="2", plan_attempt="1", verdict_attempt="2",
        )
        self.assertEqual(len(chromium_problems), 1, chromium_problems)
        self.assertIn("Re-run all jobs", chromium_problems[0])

        # CLI writes ::error:: and GITHUB_STEP_SUMMARY on partial rerun.
        with tempfile.TemporaryDirectory() as tmp:
            summary = Path(tmp) / "summary.md"
            env = {
                **os.environ,
                "NEEDS": json.dumps(admitted(ok_conn_server, event="push", publish=True)),
                "SELECTED": json.dumps(selected),
                "EVENT": "push",
                "REF": "refs/heads/main",
                "REPO": "hardimpactdev/orbit",
                "PUBLISH": "true",
                "ADMISSION": "admitted",
                "APPLE_SIGN_CONN_SERVER": "true",
                "RUN_ATTEMPT": "2",
                "PLAN_ATTEMPT": "1",
                "VERDICT_ATTEMPT": "1",
                "APPLE_SIGNING_CONN_SERVER_ATTEMPT": "1",
                "GITHUB_STEP_SUMMARY": str(summary),
            }
            proc = subprocess.run([sys.executable, str(HERE / "gate.py")], env=env, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 1)
            self.assertIn("::error::", proc.stdout)
            self.assertIn("Re-run all jobs", proc.stdout)
            self.assertIn("Partial Workflow Rerun Refused", summary.read_text())


if __name__ == "__main__":
    unittest.main()
