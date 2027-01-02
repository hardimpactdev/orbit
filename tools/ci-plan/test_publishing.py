"""Publication is a reviewed opt-in (publishing.json), enforced in the workflows themselves.

The workflow jobs that write releases are simulated here: their real `if:` expressions are read
from the YAML and evaluated against a push to main, with the switch off and then on. Planning the
whole import as a main push runs in monorepo/test_check.py (it needs git history and cargo)."""

import copy
from functools import cache
from pathlib import Path
import json
import re
import subprocess
import sys
import tempfile
import unittest

import yaml

import gate
import publishing
from surfaces import CHECK_JOBS

HERE = Path(__file__).resolve().parent
WORKFLOWS = HERE.parents[1] / ".github/workflows"
TOKEN = re.compile(r"\b(?:needs\.[\w-]+\.(?:outputs\.[\w-]+|result)|github\.[\w.]+|vars\.\w+|inputs\.\w+)")


def evaluate(expression, context):
    """A GitHub `if:` over the context values it names (missing ones are empty, as on GitHub)."""
    text = expression.strip()
    text = re.sub(r"^\$\{\{|\}\}$", "", text).strip()
    text = TOKEN.sub(lambda m: repr(context.get(m[0], "")), text)
    text = text.replace("always()", "True").replace("&&", " and ").replace("||", " or ")
    text = re.sub(r"!(?!=)", " not ", text)
    return bool(eval(text, {"__builtins__": {}}, {}))  # noqa: S307 - the workflows' own conditions


@cache
def _workflow(name):
    return yaml.safe_load((WORKFLOWS / name).read_text())


def load_workflow(name):
    # Parse each checked-in workflow once. Callers can edit even nested jobs and steps.
    return copy.deepcopy(_workflow(name))


def jobs(name):
    return load_workflow(name)["jobs"]


def simulate_ci(outputs, *, event="push", ref="refs/heads/main", repo="hardimpactdev/orbit"):
    """ci.yml on GitHub for a plan's outputs: every selected check passes, the rest skip, then
    each release and Apple signing-input job runs exactly when its own `if:` holds. Returns the
    Required checks needs."""
    selected = json.loads(outputs["selected"])
    needs = {"plan": {"result": "success"}}
    needs |= {job: {"result": "success" if job in selected else "skipped"} for job in CHECK_JOBS}
    needs["verdict"] = {"result": "success" if not gate.verdict(needs, selected, proved=False, event=event,
                                                                checks_only=True) else "failure"}
    enriched = {
        "apple_sign_conn_server": False,
        "apple_sign_agent": False,
        "apple_sign_conn": False,
        "apple_sign_orbit": False,
        "apple_sign_remote_control": False,
        "apple_deliver_polar": False,
        **outputs,
    }
    context = {"github.event_name": event, "github.ref": ref, "github.repository": repo,
               **{f"needs.plan.outputs.{k}": (json.dumps(v) if isinstance(v, bool) else str(v))
                  for k, v in enriched.items()}}
    workflow = jobs("ci.yml")
    context["needs.plan.result"] = "success"
    admitted = evaluate(workflow[gate.ADMISSION_JOB]["if"], context)
    needs[gate.ADMISSION_JOB] = {"result": "success" if admitted else "skipped"}
    if admitted:
        # The plan's `outputs` are what an admitted push builds. A superseded one gives no other output.
        superseded_by = outputs.get("superseded_by", "")
        context["needs.admission.outputs.superseded_by"] = superseded_by
        for key in () if superseded_by else ("hub_changed", "agent_changed", "dns_changed", "bus_changed", "apple_sign_agent"):
            context[f"needs.admission.outputs.{key}"] = json.dumps(enriched.get(key, False))
    for job in (*gate.RELEASE_JOBS, *gate.APPLE_SIGNING_JOBS):
        for dependency, entry in needs.items():
            context[f"needs.{dependency}.result"] = entry["result"]
        runs = evaluate(workflow[job]["if"], context)
        needs[job] = {"result": "success" if runs else "skipped"}
    return needs


def required(needs, outputs, *, event="push", ref="refs/heads/main", repo="hardimpactdev/orbit"):
    superseded_by = outputs.get("superseded_by", "")
    built = {} if superseded_by else outputs
    return gate.verdict(needs, json.loads(outputs["selected"]), proved=False, event=event, ref=ref, repo=repo,
                        hub_changed=built.get("hub_changed", False), agent_changed=built.get("agent_changed", False),
                        dns_changed=built.get("dns_changed", False),
                        bus_changed=built.get("bus_changed", False), publish=outputs["publish"],
                        admission="superseded" if superseded_by else "admitted", superseded_by=superseded_by,
                        apple_sign_conn_server=outputs.get("apple_sign_conn_server", False),
                        apple_sign_agent=built.get("apple_sign_agent", False),
                        apple_sign_conn=outputs.get("apple_sign_conn", False),
                        apple_sign_remote_control=outputs.get("apple_sign_remote_control", False),
                        apple_sign_orbit=outputs.get("apple_sign_orbit", False),
                        apple_deliver_polar=outputs.get("apple_deliver_polar", False))


class PublishingSwitchTests(unittest.TestCase):
    def test_the_checked_in_switches(self):
        # builds-main keeps Orbit's existing main builds (the Hub and Agent release pipeline);
        # static-php publishes proven native builds. builds-rehearsal and core-yaml-nightly stay off until their own reviewed opt-in.
        self.assertEqual(publishing.load(), {"builds-main": True, "builds-rehearsal": False, "static-php": True, "core-yaml-nightly": False})

    def test_the_switch_file_is_strict(self):
        for text in ("", "[]", '{"builds-main": false}', '{"builds-main": "true", "static-php": false, '
                     '"core-yaml-nightly": false}', '{"builds-main": false, "builds-rehearsal": false, "static-php": false, '
                     '"core-yaml-nightly": false, "extra": true}'):
            with self.subTest(text=text), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "publishing.json"
                path.write_text(text)
                with self.assertRaises(publishing.PublishingError):
                    publishing.load(path)
        with self.assertRaises(publishing.PublishingError):
            publishing.enabled("conn-server-release")

    def test_the_command_prints_outputs_and_require_fails_closed(self):
        run = lambda *args: subprocess.run([sys.executable, str(HERE / "publishing.py"), *args],
                                           capture_output=True, text=True)
        for name in publishing.PUBLISHERS:
            on = publishing.load()[name]
            self.assertEqual(run(name).stdout, f"enabled={str(on).lower()}\n")
            self.assertEqual(run("--require", name).returncode, 0 if on else 1)
        self.assertEqual(run().returncode, 2)


class WorkflowPublicationTests(unittest.TestCase):
    def outputs(self, publish):
        # The plan of the whole import as a main push (monorepo/test_check.py plans it for real).
        return {"selected": json.dumps(sorted(CHECK_JOBS)), "releases": '["orbit-hub","orbit-agent"]',
                "hub_changed": True, "agent_changed": True, "publish": publish}

    def test_ci_main_push_publishes_nothing_while_off_and_everything_after_opt_in(self):
        off = self.outputs(False)
        needs = simulate_ci(off)
        self.assertEqual({job: needs[job]["result"] for job in gate.RELEASE_JOBS},
                         {job: "skipped" for job in gate.RELEASE_JOBS})
        self.assertEqual(required(needs, off), [])
        on = self.outputs(True)
        needs = simulate_ci(on)
        self.assertEqual({job: needs[job]["result"] for job in gate.RELEASE_JOBS},
                         {job: "success" for job in gate.RELEASE_JOBS})
        self.assertEqual(required(needs, on), [])
        # Pull requests and dispatches never publish, switch on or off.
        for event, ref in (("pull_request", "refs/pull/1/merge"), ("workflow_dispatch", "refs/heads/main")):
            needs = simulate_ci(on, event=event, ref=ref)
            self.assertTrue(all(needs[job]["result"] == "skipped" for job in gate.RELEASE_JOBS), event)

    def test_with_the_checked_in_switch_only_a_main_push_that_changed_a_binary_builds(self):
        """Upstream Orbit's conditions: a main push that changed the Hub or the Agent builds that
        binary (the macOS agent only for an Agent change) and publishes it. A change to neither (Conn or
        docs only), a pull request, a merge group, a dispatch or another branch builds nothing."""
        publish = publishing.enabled("builds-main")
        self.assertIs(publish, True)

        def outputs(hub, agent):
            releases = [n for n, on in (("orbit-hub", hub), ("orbit-agent", agent)) if on]
            return {"selected": json.dumps(sorted(CHECK_JOBS)), "releases": json.dumps(releases),
                    "hub_changed": hub, "agent_changed": agent, "publish": publish}

        for hub, agent, expected in ((True, False, ("release-binaries", "publish")),
                                         (False, True, gate.RELEASE_JOBS), (True, True, gate.RELEASE_JOBS),
                                         (False, False, ())):
            with self.subTest(hub=hub, agent=agent):
                out = outputs(hub, agent)
                needs = simulate_ci(out)
                self.assertEqual({job for job in gate.RELEASE_JOBS if needs[job]["result"] == "success"}, set(expected))
                self.assertEqual(required(needs, out), [])
        out = outputs(True, True)
        for event, ref in (("pull_request", "refs/pull/1/merge"), ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1"),
                           ("workflow_dispatch", "refs/heads/main"), ("push", "refs/heads/feature")):
            with self.subTest(event=event, ref=ref):
                needs = simulate_ci(out, event=event, ref=ref)
                self.assertTrue(all(needs[job]["result"] == "skipped" for job in gate.RELEASE_JOBS))
                if event != "push":
                    self.assertEqual(required(needs, out, event=event), [])
                    # Negative control: a release job that ran anyway fails Required checks.
                    ran = dict(needs, publish={"result": "success"})
                    self.assertTrue(required(ran, out, event=event))
        # Negative control: on an eligible main push, a release job that was skipped fails Required checks.
        needs = simulate_ci(out)
        self.assertTrue(required(dict(needs, **{"release-binaries": {"result": "skipped"}}), out))

    def test_a_superseded_push_builds_no_binary_and_keeps_its_own_signing_inputs(self):
        out = self.outputs(True) | {"apple_sign_agent": True, "apple_sign_conn": True, "superseded_by": "b" * 40}
        needs = simulate_ci(out)
        self.assertEqual({job: needs[job]["result"] for job in gate.RELEASE_JOBS},
                         {job: "skipped" for job in gate.RELEASE_JOBS})
        self.assertEqual(needs["apple-signing-inputs"]["result"], "success")
        self.assertEqual(required(needs, out), [])
        # The agent is signed from the build of its own run, so alone it asks for no signing input.
        agent = out | {"apple_sign_conn": False}
        needs = simulate_ci(agent)
        self.assertEqual(needs["apple-signing-inputs"]["result"], "skipped")
        self.assertEqual(required(needs, agent), [])

    def test_every_ci_release_job_reads_the_switch(self):
        workflow = jobs("ci.yml")
        for job in gate.RELEASE_JOBS:
            self.assertIn("needs.plan.outputs.publish == 'true'", workflow[job]["if"], job)
        self.assertEqual(workflow["plan"]["outputs"]["publish"], "${{ steps.plan.outputs.publish }}")
        env = next(step for step in workflow["required"]["steps"] if step.get("name") == "Verify every stage")["env"]
        self.assertEqual(env["PUBLISH"], "${{ needs.plan.outputs.publish }}")

    def test_retention_runs_after_a_successful_main_push_run_and_nothing_waits_for_it(self):
        workflow = load_workflow("prune-main-builds.yml")
        trigger = workflow.get("on", workflow.get(True))  # YAML 1.1 reads a bare `on` as true.
        self.assertEqual(trigger, {"workflow_run": {"workflows": [load_workflow("ci.yml")["name"]],
                                                    "types": ["completed"], "branches": ["main"]}})
        (job,) = workflow["jobs"].values()
        run = "github.event.workflow_run"
        good = {"github.repository": "hardimpactdev/orbit", f"{run}.event": "push", f"{run}.head_branch": "main",
                f"{run}.head_repository.full_name": "hardimpactdev/orbit", f"{run}.conclusion": "success"}
        self.assertTrue(evaluate(job["if"], good))
        for change in ({"github.repository": "fork/orbit"}, {f"{run}.event": "pull_request"}, {f"{run}.event": "merge_group"},
                       {f"{run}.head_branch": "topic"}, {f"{run}.head_repository.full_name": "fork/orbit"},
                       {f"{run}.conclusion": "failure"}, {f"{run}.conclusion": "cancelled"}):
            self.assertFalse(evaluate(job["if"], good | change), change)
        # ci.yml, whose completion the Hub waits for, deletes no build.
        for name, ci_job in jobs("ci.yml").items():
            for step in ci_job.get("steps") or []:
                self.assertNotRegex(str(step.get("run", "")), r"github\.py (conn-server-)?prune", name)

    def switch_job(self, workflow, name):
        job = jobs(workflow)["publishing"]
        self.assertEqual(job["runs-on"], "ubuntu-24.04")
        self.assertEqual(job["permissions"], {"contents": "read"})
        checkout = job["steps"][0]
        self.assertNotIn("ref", checkout["with"])  # the run's own commit, never an input ref
        # A whole-tree checkout: a sparse one implies --filter=blob:none, whose promisor fetch has no retry.
        self.assertNotIn("sparse-checkout", checkout["with"])
        self.assertNotIn("filter", checkout["with"])
        self.assertIn(f"publishing.py {name} ", job["steps"][1]["run"] + " ")

    def test_static_php_publishes_only_after_opt_in(self):
        self.switch_job("static-php.yml", "static-php")
        publish = jobs("static-php.yml")["publish"]
        self.assertIn("publishing", publish["needs"])
        self.assertIn("python3 tools/ci-plan/publishing.py --require static-php",
                      [step.get("run") for step in publish["steps"]])
        base = {"github.event_name": "push", "github.ref": "refs/heads/main", "github.repository": "hardimpactdev/orbit"}
        base.update({f"needs.{job}.result": "success" for job in publish["needs"]})
        self.assertIn("always()", publish["if"])
        for result in ("skipped", "failure", "cancelled"):
            self.assertFalse(evaluate(publish["if"], base | {"needs.verified.result": result,
                                                             "needs.publishing.outputs.enabled": "true"}))
        for enabled, runs in (("false", False), ("true", True)):
            self.assertEqual(evaluate(publish["if"], base | {"needs.publishing.outputs.enabled": enabled}), runs)
        self.assertFalse(evaluate(publish["if"], base | {"needs.publishing.outputs.enabled": ""}))
        self.assertFalse(evaluate(publish["if"], base | {"github.repository": "fork/orbit",
                                                         "needs.publishing.outputs.enabled": "true"}))

    def test_core_yaml_nightly_needs_the_switch_and_its_variable(self):
        self.switch_job("core-yaml-nightly.yml", "core-yaml-nightly")
        upgrade = jobs("core-yaml-nightly.yml")["upgrade"]
        self.assertEqual(upgrade["needs"], "publishing")
        base = {"github.ref": "refs/heads/main"}
        for variable, enabled, runs in (("enabled", "false", False), ("", "true", False), ("enabled", "true", True)):
            context = base | {"vars.ORBIT_CORE_YAML_NIGHTLY": variable, "needs.publishing.outputs.enabled": enabled}
            self.assertEqual(evaluate(upgrade["if"], context), runs, context)

    def test_the_evaluator_reads_github_expressions(self):
        context = {"needs.a-b.result": "success", "github.ref": "refs/heads/main"}
        self.assertTrue(evaluate("always() && needs.a-b.result == 'success'", context))
        self.assertFalse(evaluate("${{ needs.a-b.result != 'success' || github.ref == 'x' }}", context))
        self.assertTrue(evaluate("!(needs.missing.result == 'success')", context))

    def test_apple_signing_inputs_simulated_across_events_repos_and_targets(self):
        base = {
            "selected": json.dumps(["rust"]),
            "releases": "[]",
            "hub_changed": False,
            "agent_changed": False,
            "publish": True,
            "apple_sign_conn_server": False,
            "apple_sign_agent": False,
            "apple_sign_conn": False,
        }
        # Conn Server-only main push runs apple-signing-inputs, skips builds-main release jobs.
        conn_server = base | {"apple_sign_conn_server": True}
        needs = simulate_ci(conn_server)
        self.assertEqual(needs["apple-signing-inputs"]["result"], "success")
        self.assertTrue(all(needs[j]["result"] == "skipped" for j in gate.RELEASE_JOBS))
        self.assertEqual(required(needs, conn_server), [])

        # Orbit Agent main push runs release jobs + apple-signing-inputs when publish=True.
        tech = base | {"releases": '["orbit-agent"]', "agent_changed": True, "apple_sign_agent": True}
        needs = simulate_ci(tech)
        self.assertEqual(needs["apple-signing-inputs"]["result"], "success")
        self.assertEqual(needs["release-agent-darwin"]["result"], "success")
        self.assertEqual(required(needs, tech), [])

        # Orbit Agent with publish=False skips release-agent-darwin and apple-signing-inputs.
        tech_off = tech | {"publish": False}
        needs = simulate_ci(tech_off)
        self.assertEqual(needs["release-agent-darwin"]["result"], "skipped")
        self.assertEqual(needs["apple-signing-inputs"]["result"], "skipped")
        self.assertEqual(required(needs, tech_off), [])

        # Conn-only main push runs apple-signing-inputs (readiness packaging).
        cmd = base | {"apple_sign_conn": True}
        needs = simulate_ci(cmd)
        self.assertEqual(needs["apple-signing-inputs"]["result"], "success")
        self.assertEqual(required(needs, cmd), [])

        remote = base | {"apple_sign_remote_control": True}
        needs = simulate_ci(remote)
        self.assertEqual(needs["apple-signing-inputs"]["result"], "success")
        self.assertEqual(required(needs, remote), [])

        # iOS-only main push runs apple-signing-inputs (build-ios -> attest-ios -> verify-ios).
        ios = base | {"apple_deliver_polar": True}
        needs = simulate_ci(ios)
        self.assertEqual(needs["apple-signing-inputs"]["result"], "success")
        self.assertTrue(all(needs[j]["result"] == "skipped" for j in gate.RELEASE_JOBS))
        self.assertEqual(required(needs, ios), [])

        # Non-main, PR, merge_group, dispatch, tag, or fork repo NEVER run apple-signing-inputs.
        all_targets = tech | {"apple_sign_conn_server": True, "apple_sign_conn": True}
        for event, ref, repo in (
            ("pull_request", "refs/pull/1/merge", "hardimpactdev/orbit"),
            ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1", "hardimpactdev/orbit"),
            ("workflow_dispatch", "refs/heads/main", "hardimpactdev/orbit"),
            ("push", "refs/heads/feature", "hardimpactdev/orbit"),
            ("push", "refs/tags/conn-server-v0.7.7", "hardimpactdev/orbit"),
            ("push", "refs/heads/main", "fork/orbit"),
        ):
            with self.subTest(event=event, ref=ref, repo=repo):
                needs = simulate_ci(all_targets, event=event, ref=ref, repo=repo)
                self.assertEqual(needs["apple-signing-inputs"]["result"], "skipped")
                self.assertEqual(required(needs, all_targets, event=event, ref=ref, repo=repo), [])


if __name__ == "__main__":
    unittest.main()
