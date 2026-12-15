"""The workflows agree with the planner and the gate: every check job reads `selected`, Required
checks needs every job, the Conn workflows are callable with the inputs ci.yml passes, nothing
reads a secret or runs on a self-hosted runner except ci.yml's reviewed macos-agent opt-in, and
the moved Conn workflows read their files from conn/."""

from pathlib import Path
import math
import os
import re
import shutil
import stat
import subprocess
import tempfile
import unittest

import yaml

import gate
import github
import surfaces

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github/workflows"

# GitHub-hosted runner labels; Apple jobs use exactly xcode-27 (the GA macOS 27 arm64 image).
# Custom self-hosted labels such as orbit-mini-vm are never added here.
HOSTED_RUNNER_RE = re.compile(r"((ubuntu|macos)-\d+(\.\d+)?|xcode-27)$")
RUST_HOSTED_RUNS_ON = "${{ github.event.repository.private && 'ubuntu-24.04-8core' || 'ubuntu-24.04' }}"
# The single reviewed self-hosted routing expression for ci.yml's read-only macos-agent job.
MACOS_AGENT_MINI_VM_RUNS_ON = (
    "${{ vars.ORBIT_MINI_VM_ENABLED == 'true'"
    " && github.repository == 'hardimpactdev/orbit'"
    " && ((github.actor != ''"
    " && !endsWith(github.actor, '[bot]')"
    " && github.triggering_actor != ''"
    " && !endsWith(github.triggering_actor, '[bot]')"
    " && github.event.sender.type == 'User'"
    " && ((github.event_name == 'push' && github.ref == 'refs/heads/main')"
    " || (github.event_name == 'pull_request'"
    " && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit'"
    " && github.event.pull_request.user.type == 'User'"
    " && github.event.pull_request.user.login != ''"
    " && !endsWith(github.event.pull_request.user.login, '[bot]')"
    " && (github.event.pull_request.author_association == 'OWNER'"
    " || github.event.pull_request.author_association == 'MEMBER'"
    " || github.event.pull_request.author_association == 'COLLABORATOR'"
    " || (github.event.pull_request.user.id == 18613261"
    " && github.actor_id == '18613261'"
    " && github.triggering_actor == github.actor)))))"
    " || (github.event_name == 'pull_request'"
    " && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit'"
    " && github.event.pull_request.user.type == 'Bot'"
    " && github.event.pull_request.user.login == 'orbit-nckrtl[bot]'"
    " && github.event.pull_request.user.id == 331678173"
    " && github.actor == 'orbit-nckrtl[bot]'"
    " && github.actor_id == '331678173'"
    " && github.triggering_actor == 'orbit-nckrtl[bot]'"
    " && github.event.sender.type == 'Bot'"
    " && github.event.sender.login == 'orbit-nckrtl[bot]'"
    " && github.event.sender.id == 331678173))"
    " && 'orbit-mini-vm' || 'xcode-27' }}"
)


class _GHValue:
    """GitHub Actions expression value: case-insensitive strings and mixed-type numeric coercion."""

    def __init__(self, value):
        self.value = value

    @staticmethod
    def _to_number(value):
        if value is None:
            return 0.0
        if isinstance(value, bool):
            return 1.0 if value else 0.0
        if isinstance(value, (int, float)):
            return float(value)
        if isinstance(value, str):
            stripped = value.strip()
            if stripped == "":
                return 0.0
            try:
                return float(stripped)
            except ValueError:
                return math.nan
        return math.nan

    def __bool__(self):
        v = self.value
        if v is None:
            return False
        if isinstance(v, bool):
            return v
        if isinstance(v, (int, float)):
            return v != 0 and not math.isnan(v)
        return bool(v)

    def __eq__(self, other):
        a = self.value
        b = other.value if isinstance(other, _GHValue) else other
        if a is None and b is None:
            return True
        if isinstance(a, bool) and isinstance(b, bool):
            return a is b
        if (
            isinstance(a, (int, float))
            and not isinstance(a, bool)
            and isinstance(b, (int, float))
            and not isinstance(b, bool)
        ):
            return float(a) == float(b)
        if isinstance(a, str) and isinstance(b, str):
            return a.lower() == b.lower()
        na, nb = self._to_number(a), self._to_number(b)
        return not (math.isnan(na) or math.isnan(nb)) and na == nb

    def __ne__(self, other):
        return not self.__eq__(other)

    def __str__(self):
        v = self.value
        if v is None:
            return ""
        if isinstance(v, bool):
            return "true" if v else "false"
        return str(v)


_GH_EXPR_PART = re.compile(
    r"'[^']*'"
    r"|\b(?:needs\.[\w-]+\.(?:outputs\.[\w-]+|result)|github\.[\w.]+|vars\.\w+|runner\.\w+|env\.\w+|inputs\.\w+)\b"
    r"|&&|\|\||!(?!=)"
)


def eval_github_expression(expression, context):
    """Evaluate a GitHub Actions expression with case-insensitive/numeric equality and endsWith."""
    text = expression.strip()
    if text.startswith("${{") and text.endswith("}}"):
        text = text[3:-2].strip()

    def replace(match):
        token = match.group(0)
        if token.startswith("'"):
            return f"_GHValue({token})"
        if token == "&&":
            return " and "
        if token == "||":
            return " or "
        if token == "!":
            return " not "
        return f"_GHValue({context.get(token)!r})"

    translated = _GH_EXPR_PART.sub(replace, text)
    return eval(
        translated,
        {"__builtins__": {}},
        {
            "_GHValue": _GHValue,
            "always": lambda: True,
            "endsWith": lambda value, suffix: str(value).lower().endswith(str(suffix).lower()),
        },
    )  # noqa: S307 - evaluates the repo's own workflow expressions


def runner_policy_problem(workflow_name, job_name, runner):
    """Return None when `runner` satisfies the workflow runner policy, else an error message."""
    if "self-hosted" in str(runner):
        return f"{workflow_name} {job_name}: uses self-hosted label ({runner!r})"
    if workflow_name == "ci.yml" and job_name == "rust":
        if runner != RUST_HOSTED_RUNS_ON:
            return f"ci.yml rust: expected hosted visibility expression, got {runner!r}"
        return None
    if workflow_name == "ci.yml" and job_name == "macos-agent":
        if runner != MACOS_AGENT_MINI_VM_RUNS_ON:
            return f"ci.yml macos-agent: expected exact reviewed Mini VM routing expression, got {runner!r}"
        return None
    if "vars." in str(runner):
        return f"{workflow_name} {job_name}: vars.* is forbidden in runs-on ({runner!r})"
    if not isinstance(runner, str) or HOSTED_RUNNER_RE.fullmatch(runner) is None:
        return f"{workflow_name} {job_name}: {runner!r} is not an allowed GitHub-hosted runner"
    return None


def load(name):
    document = yaml.safe_load((WORKFLOWS / name).read_text())
    # YAML 1.1 reads the `on:` key as True.
    document["on"] = document.pop(True, document.get("on"))
    return document


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.ci = load("ci.yml")
        self.jobs = self.ci["jobs"]

    def test_triggers(self):
        self.assertEqual(set(self.ci["on"]), {"pull_request", "merge_group", "push", "workflow_dispatch"})
        self.assertEqual(self.ci["on"]["push"], {"branches": ["main"]})
        self.assertNotIn("paths", str(self.ci["on"]))

    def test_every_check_job_runs_exactly_when_selected(self):
        self.assertEqual(set(self.jobs) - {"plan", "required", gate.VERDICT_JOB},
                         set(surfaces.CHECK_JOBS) | set(gate.RELEASE_JOBS))
        for job in surfaces.CHECK_JOBS:
            with self.subTest(job):
                condition = self.jobs[job]["if"]
                self.assertIn(f"contains(fromJSON(needs.plan.outputs.selected || '[]'), '{job}')", condition)
                self.assertIn("needs.plan.outputs.proved != 'true'", condition)

    def test_required_checks_needs_every_job_and_runs_the_gate(self):
        required = self.jobs["required"]
        self.assertEqual(required["name"], github.CHECK)
        self.assertEqual(required["if"], "always()")
        self.assertEqual(set(required["needs"]), set(self.jobs) - {"required"})
        steps = {step.get("name"): step for step in required["steps"]}
        verify = steps["Verify every stage"]
        self.assertEqual(verify["run"], "python3 tools/ci-plan/gate.py")
        self.assertEqual(verify["env"]["NEEDS"], "${{ toJSON(needs) }}")
        self.assertIn(f"ci-tree-{github.PROOF_VERSION}-", steps["Publish the tree proof"]["with"]["name"])
        self.assertIn("plan_digest", steps["Publish the tree proof"]["with"]["name"])
        # Exactly one job is named Required checks across every workflow.
        names = [job.get("name") for path in WORKFLOWS.glob("*.yml")
                 for job in (load(path.name).get("jobs") or {}).values()]
        self.assertEqual(names.count(github.CHECK), 1)

    def test_only_the_plan_job_reads_pull_requests(self):
        # The proof lookup reads pull requests and their events (github.py proof); read access only.
        self.assertEqual(self.ci["permissions"], {"contents": "read"})
        self.assertEqual(self.jobs["plan"]["permissions"],
                         {"contents": "read", "actions": "read", "pull-requests": "read"})
        others = [name for name, job in self.jobs.items() if "pull-requests" in (job.get("permissions") or {})]
        self.assertEqual(others, ["plan"])

    def test_plan_outputs_cover_what_jobs_read(self):
        outputs = set(self.jobs["plan"]["outputs"])
        text = (WORKFLOWS / "ci.yml").read_text()
        self.assertEqual(set(re.findall(r"needs\.plan\.outputs\.(\w+)", text)) - outputs, set())

    def test_swift_ipc_static_php_and_nightly_run_through_ci_only(self):
        from test_publishing import evaluate
        # Swift IPC: a called workflow, required through ci.yml's plan and verdicts; no own trigger.
        self.assertEqual(set(load("macos-ipc.yml")["on"]), {"workflow_call"})
        job = self.jobs["macos-ipc"]
        self.assertEqual(job["uses"], "./.github/workflows/macos-ipc.yml")
        self.assertEqual(job["if"], "contains(fromJSON(needs.plan.outputs.selected || '[]'), 'macos-ipc') "
                                    "&& needs.plan.outputs.proved != 'true'")
        for gate_job in ("verdict", "required"):
            self.assertIn("macos-ipc", self.jobs[gate_job]["needs"])
        swift = load("macos-ipc.yml")["jobs"]["swift"]["steps"]
        self.assertEqual(swift[-1]["run"], "apps/macos/scripts/test-ipc.sh")
        # Static PHP: validated in tooling for pull requests and merge groups; the publisher keeps main.
        static = load("static-php.yml")["on"]
        self.assertEqual(set(static), {"push", "workflow_dispatch"})
        self.assertEqual(static["push"]["branches"], ["main"])
        steps = {s.get("name"): s for s in self.jobs["tooling"]["steps"]}
        step = steps["Static PHP definition, pins and script tests"]
        self.assertEqual(step["run"].split("\n")[:2], ["python3 tools/static-php/build.py verify-pins",
                                                       "python3 -m unittest discover -s tools/static-php -p 'test_*.py'"])
        self.assertNotIn("gh ", step["run"])
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["static_php"], "${{ steps.plan.outputs.static_php }}")
        # Core YAML nightly: its feature-enabled check in the rust job; the package step needs packages.
        rust = {s.get("name"): s for s in self.jobs["rust"]["steps"]}
        nightly = rust["Core YAML nightly updater clippy and tests"]
        self.assertIn("cargo clippy --locked -p orbit-core-yaml --features nightly --bin core-yaml-nightly --tests -- -D warnings", nightly["run"])
        self.assertIn("cargo test --locked -p orbit-core-yaml --features nightly --bin core-yaml-nightly", nightly["run"])
        self.assertNotIn("cargo run", nightly["run"])
        packages = rust["Clippy, nextest, and doctests"]
        for value, runs in (("true", True), ("false", False), ("", False)):
            self.assertEqual(evaluate(nightly["if"], {"needs.plan.outputs.core_yaml_nightly": value}), runs)
        for value, runs in (("orbit-agent", True), ("", False)):
            self.assertEqual(evaluate(packages["if"], {"needs.plan.outputs.packages": value}), runs)
        self.assertEqual(self.ci["jobs"]["plan"]["outputs"]["core_yaml_nightly"], "${{ steps.plan.outputs.core_yaml_nightly }}")
        # A selected macos-ipc or tooling job that is missing, skipped, cancelled or failed fails both
        # verdicts, for pull requests and merge groups alike; only success passes.
        for selected in (["macos-ipc"], ["tooling"], ["rust"]):
            job = selected[0]
            base = {"plan": {"result": "success"}} | {j: {"result": "skipped"} for j in surfaces.CHECK_JOBS}
            for event in ("pull_request", "merge_group"):
                self.assertEqual(gate.verdict(base | {job: {"result": "success"}}, selected, proved=False, event=event,
                                              checks_only=True), [])
                for state in ("skipped", "failure", "cancelled"):
                    self.assertTrue(gate.verdict(base | {job: {"result": state}}, selected, proved=False, event=event,
                                                 checks_only=True), (job, state))
                absent = {k: v for k, v in base.items() if k != job}
                self.assertTrue(gate.verdict(absent, selected, proved=False, event=event, checks_only=True))

    def test_tooling_runs_the_release_tool_suite_when_planned(self):
        from test_publishing import evaluate
        tooling = self.jobs["tooling"]
        checkout = tooling["steps"][0]["with"]
        # Every file the suite reads, workflows included; the suite is one of the tooling checks, which
        # fetch the whole history (test_tooling_fetches_the_history_only_for_its_own_checks).
        self.assertNotIn("sparse-checkout", checkout)
        self.assertTrue(surfaces.Selection(release_tools=True).conn_jobs()["tooling_checks"])
        steps = {s.get("name"): s for s in tooling["steps"]}
        node, suite = steps["Setup Node for the Conn Server release tools"], steps["Conn Server release tools"]
        self.assertEqual(node["with"]["node-version"], load("conn-server-checks.yml")["env"]["NODE_VERSION"])
        self.assertEqual(node["uses"], next(s["uses"] for s in load("conn-server-checks.yml")["jobs"]["check"]["steps"]
                                            if s.get("name") == "Setup Node"))
        self.assertEqual((suite["working-directory"], suite["run"]), ("conn/apps/server", "node --test tools/release/*.test.mjs"))
        # The same suite as tools/check.sh's, which the server checks run.
        self.assertIn('"release tools" node --test tools/release/*.test.mjs', (ROOT / "conn/apps/server/tools/check.sh").read_text())
        for step in (node, suite):
            for value, runs in (("true", True), ("false", False), ("", False)):
                self.assertEqual(evaluate(step["if"], {"needs.plan.outputs.conn_release_tools": value}), runs)

    def test_tooling_runs_the_static_gateway_inventory_apart_from_its_own_checks(self):
        from test_publishing import evaluate
        tooling = self.jobs["tooling"]
        steps = {s.get("name"): s for s in tooling["steps"]}
        # Its own checks run when they did before; the inventory only when planned.
        for name in ("Install actionlint", "Lint every workflow", "Monorepo checks"):
            for value, runs in (("true", True), ("false", False), ("", False)):
                self.assertEqual(evaluate(steps[name]["if"], {"needs.plan.outputs.tooling_checks": value}), runs, name)
        yaml_step = steps["Ensure PyYAML is available for the Gateway inventory"]
        inventory = steps["Gateway inventory, callers and gate test names (static)"]
        names = list(steps)
        self.assertLess(names.index(yaml_step["name"]), names.index(inventory["name"]))
        for step in (yaml_step, inventory):
            for value, runs in (("true", True), ("false", False), ("", False)):
                self.assertEqual(evaluate(step["if"], {"needs.plan.outputs.gateway_inventory": value}), runs)
        run = inventory["run"]
        for command in ("python3 -I contracts/gateway-inventory/callers.py check",
                        "python3 -I contracts/gateway_inventory.py check --require-callers",
                        "python3 -I tools/ci-plan/gate_names.py check",
                        "python3 -m unittest contracts/test_gateway_inventory.py contracts/gateway-inventory/test_callers.py"):
            self.assertIn(command, run)
        self.assertIn("pipefail", run)
        # Static: no build, no catalogue (the API job joins the real one), no network.
        for word in ("cargo", "--catalogue", "curl", "check-gateway"):
            self.assertNotIn(word, run)
        for script in ("contracts/gateway-inventory/callers.py", "contracts/gateway_inventory.py",
                       "tools/ci-plan/gate_names.py", "contracts/test_gateway_inventory.py",
                       "contracts/gateway-inventory/test_callers.py"):
            self.assertTrue((ROOT / script).exists(), script)
        for output in ("gateway_inventory", "tooling_checks"):
            self.assertEqual(self.ci["jobs"]["plan"]["outputs"][output], f"${{{{ steps.plan.outputs.{output} }}}}")
        # The job runs exactly when either is planned: `selected` names tooling for both.
        for inventory_on, checks_on in ((True, False), (False, True), (True, True)):
            selection = surfaces.Selection(gateway_inventory=inventory_on, tooling=checks_on)
            self.assertIn("tooling", selection.jobs())
            self.assertEqual(selection.conn_jobs()["gateway_inventory"], inventory_on)
            self.assertEqual(selection.conn_jobs()["tooling_checks"], checks_on)
        self.assertNotIn("tooling", surfaces.Selection().jobs())

    def test_tooling_fetches_the_history_only_for_its_own_checks(self):
        # verify-import needs every commit; the static inventory alone reads the tree, so a shallow clone.
        from test_publishing import TOKEN
        checkout = next(s for s in self.jobs["tooling"]["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        expression = str(checkout["with"]["fetch-depth"])
        self.assertTrue(expression.startswith("${{") and expression.endswith("}}"), expression)
        self.assertIn("needs.plan.outputs.tooling_checks", expression)

        def depth(value):  # GitHub's `&&`/`||` return an operand, and `0` is falsy, as in Python
            text = TOKEN.sub(lambda m: repr({"needs.plan.outputs.tooling_checks": value}.get(m[0], "")),
                             expression[3:-2].strip())
            return eval(text.replace("&&", " and ").replace("||", " or "), {"__builtins__": {}}, {})  # noqa: S307

        for value, expected in (("true", 0), ("false", 1), ("", 1)):
            self.assertEqual(depth(value), expected, value)
        self.assertIn("python3 monorepo/check.py verify-import", next(
            s for s in self.jobs["tooling"]["steps"] if s.get("name") == "Monorepo checks")["run"])

    def test_conn_jobs_call_their_workflows_with_declared_inputs(self):
        for job, workflow in [("conn-gpui", "conn-gpui-checks.yml"), ("conn-server-checks", "conn-server-checks.yml"),
                              ("conn-server-ci", "conn-server-ci.yml"), ("conn-checks", "conn-checks.yml"),
                              ("conn-ios", "conn-ios-checks.yml")]:
            with self.subTest(job):
                self.assertEqual(self.jobs[job]["uses"], f"./.github/workflows/{workflow}")
                self.assertNotIn("secrets", self.jobs[job])
                declared = load(workflow)["on"]["workflow_call"].get("inputs") or {}
                self.assertEqual(set(self.jobs[job].get("with", {})) - set(declared), set())
                self.assertIn(f".github/workflows/{workflow}", github.TRUSTED)
                self.assertTrue(any(f".github/workflows/{workflow}" == p for p in surfaces.TRUSTED_PREFIXES))

    def test_hosted_runners_only_and_no_secrets(self):
        # Every checked workflow stays secret-free and GitHub-hosted, except ci.yml's single
        # reviewed macos-agent opt-in to the dedicated orbit-mini-vm runner.
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-mini-vm"))
        for path in WORKFLOWS.glob("*.yml"):
            if path.name not in {"ci.yml", "conn-gpui-checks.yml", "conn-server-checks.yml",
                                 "conn-server-ci.yml", "conn-checks.yml", "conn-ios-checks.yml", "macos-ipc.yml"}:
                continue
            text = path.read_text()
            with self.subTest(path.name):
                self.assertIsNone(re.search(r"\$\{\{[^}]*secrets\.", text))
                for name, job in load(path.name)["jobs"].items():
                    runner = job.get("runs-on")
                    if runner is None:
                        self.assertIn("uses", job)
                    else:
                        self.assertIsNone(runner_policy_problem(path.name, name, runner))

    def test_runner_policy_rejects_copied_or_altered_mini_vm_expressions(self):
        self.assertIsNone(HOSTED_RUNNER_RE.fullmatch("orbit-mini-vm"))
        self.assertIsNone(runner_policy_problem("ci.yml", "macos-agent", MACOS_AGENT_MINI_VM_RUNS_ON))
        # Copying the exact expression to any other job or workflow is refused.
        for wf, job in (
            ("ci.yml", "rust"),
            ("ci.yml", "nats"),
            ("ci.yml", "release-agent-darwin"),
            ("ci.yml", "plan"),
            ("ci.yml", "verdict"),
            ("ci.yml", "required"),
            ("ci.yml", "publish"),
            ("macos-ipc.yml", "swift"),
            ("conn-gpui-checks.yml", "macos"),
            ("conn-ios-checks.yml", "apple"),
            ("conn-server-release.yml", "macos"),
            ("conn-checks.yml", "api"),
        ):
            with self.subTest(workflow=wf, job=job):
                self.assertIsNotNone(runner_policy_problem(wf, job, MACOS_AGENT_MINI_VM_RUNS_ON))
        # Raw custom label, self-hosted arrays, arbitrary vars.*, or any altered expression fail.
        for bad in (
            "orbit-mini-vm",
            ["orbit-mini-vm"],
            ["self-hosted", "orbit-mini-vm"],
            "${{ vars.ORBIT_MINI_VM_RUNNER }}",
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("vars.ORBIT_MINI_VM_ENABLED == 'true' && ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("hardimpactdev/orbit", "other-org/orbit"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& !endsWith(github.actor, '[bot]') ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("|| github.event.pull_request.author_association == 'COLLABORATOR'",
                                                "|| github.event.pull_request.author_association == 'CONTRIBUTOR'"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(" && github.actor_id == '18613261'", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(" && github.triggering_actor == github.actor", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("github.event.pull_request.user.id == 18613261 && ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("18613261", "99999999"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(
                "github.event.pull_request.user.id == 18613261 && github.actor_id == '18613261' && github.triggering_actor == github.actor",
                "github.event.pull_request.user.login == github.actor && github.triggering_actor == github.actor",
            ),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(
                "&& github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' ",
                "",
                1,
            ),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(
                "|| (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && github.event.pull_request.user.type == 'Bot'",
                "|| (github.event_name == 'pull_request' && github.event.pull_request.user.type == 'Bot'",
            ),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(
                "|| (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && github.event.pull_request.user.type == 'Bot'",
                "|| ((github.event_name == 'pull_request' || github.event_name == 'push') && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && github.event.pull_request.user.type == 'Bot'",
            ),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.event.pull_request.user.type == 'Bot' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.event.pull_request.user.login == 'orbit-nckrtl[bot]' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.event.pull_request.user.id == 331678173 ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.actor == 'orbit-nckrtl[bot]' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.actor_id == '331678173' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.triggering_actor == 'orbit-nckrtl[bot]' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.event.sender.type == 'Bot' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("&& github.event.sender.login == 'orbit-nckrtl[bot]' ", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace(" && github.event.sender.id == 331678173", ""),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("331678173", "5011494"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("331678173", "164772419"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("orbit-nckrtl[bot]", "dependabot[bot]"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("github.event_name == 'push'",
                                                "(github.event_name == 'push' || github.event_name == 'merge_group')"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("github.event_name == 'push'",
                                                "(github.event_name == 'push' || github.event_name == 'workflow_dispatch')"),
            MACOS_AGENT_MINI_VM_RUNS_ON.replace("'orbit-mini-vm'", "'self-hosted'"),
        ):
            with self.subTest(bad=bad):
                self.assertNotEqual(bad, MACOS_AGENT_MINI_VM_RUNS_ON)
                self.assertIsNotNone(runner_policy_problem("ci.yml", "macos-agent", bad))

    def test_macos_agent_mini_vm_routing_positive_and_negative(self):
        expr = self.jobs["macos-agent"]["runs-on"]
        self.assertEqual(expr, MACOS_AGENT_MINI_VM_RUNS_ON)
        # Python and Conn release-lib policy constants stay identical.
        release_lib = (ROOT / "conn/apps/server/tools/release/release-lib.mjs").read_text()
        self.assertIn(f'"{MACOS_AGENT_MINI_VM_RUNS_ON}"', release_lib)

        pr_base = {
            "vars.ORBIT_MINI_VM_ENABLED": "true",
            "github.repository": "hardimpactdev/orbit",
            "github.event_name": "pull_request",
            "github.actor": "maintainer",
            "github.actor_id": "42424242",
            "github.triggering_actor": "maintainer",
            "github.event.sender.type": "User",
            "github.event.pull_request.head.repo.full_name": "hardimpactdev/orbit",
            "github.event.pull_request.user.type": "User",
            "github.event.pull_request.user.login": "maintainer",
            "github.event.pull_request.user.id": 42424242,
            "github.event.pull_request.author_association": "OWNER",
        }
        verified_id_pr = pr_base | {
            "github.actor": "verified-human",
            "github.actor_id": "18613261",
            "github.triggering_actor": "verified-human",
            "github.event.pull_request.user.login": "verified-human",
            "github.event.pull_request.user.id": 18613261,
            "github.event.pull_request.author_association": "CONTRIBUTOR",
        }
        official_app_bot_pr = {
            "vars.ORBIT_MINI_VM_ENABLED": "true",
            "github.repository": "hardimpactdev/orbit",
            "github.event_name": "pull_request",
            "github.actor": "orbit-nckrtl[bot]",
            "github.actor_id": "331678173",
            "github.triggering_actor": "orbit-nckrtl[bot]",
            "github.event.sender.type": "Bot",
            "github.event.sender.login": "orbit-nckrtl[bot]",
            "github.event.sender.id": 331678173,
            "github.event.pull_request.head.repo.full_name": "hardimpactdev/orbit",
            "github.event.pull_request.user.type": "Bot",
            "github.event.pull_request.user.login": "orbit-nckrtl[bot]",
            "github.event.pull_request.user.id": 331678173,
            "github.event.pull_request.author_association": "CONTRIBUTOR",
        }
        push_base = {
            "vars.ORBIT_MINI_VM_ENABLED": "true",
            "github.repository": "hardimpactdev/orbit",
            "github.event_name": "push",
            "github.ref": "refs/heads/main",
            "github.actor": "maintainer",
            "github.actor_id": "42424242",
            "github.triggering_actor": "maintainer",
            "github.event.sender.type": "User",
        }

        # Positive cases -> orbit-mini-vm
        for association in ("OWNER", "MEMBER", "COLLABORATOR"):
            ctx = pr_base | {"github.event.pull_request.author_association": association}
            self.assertEqual(str(eval_github_expression(expr, ctx)), "orbit-mini-vm", association)
        for association in ("NONE", "CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR"):
            ctx = verified_id_pr | {"github.event.pull_request.author_association": association}
            self.assertEqual(str(eval_github_expression(expr, ctx)), "orbit-mini-vm", f"verified id {association}")
        self.assertEqual(
            str(eval_github_expression(
                expr,
                {k: v for k, v in verified_id_pr.items() if k != "github.event.pull_request.author_association"},
            )),
            "orbit-mini-vm",
        )
        self.assertEqual(
            str(eval_github_expression(expr, verified_id_pr | {"github.triggering_actor": "VERIFIED-HUMAN"})),
            "orbit-mini-vm",
        )
        for association in ("CONTRIBUTOR", "NONE", "FIRST_TIME_CONTRIBUTOR"):
            ctx = official_app_bot_pr | {"github.event.pull_request.author_association": association}
            self.assertEqual(str(eval_github_expression(expr, ctx)), "orbit-mini-vm", f"official app bot {association}")
        self.assertEqual(
            str(eval_github_expression(
                expr,
                {k: v for k, v in official_app_bot_pr.items() if k != "github.event.pull_request.author_association"},
            )),
            "orbit-mini-vm",
        )
        self.assertEqual(
            str(eval_github_expression(
                expr,
                official_app_bot_pr | {
                    "github.actor": "ORBIT-NCKRTL[BOT]",
                    "github.triggering_actor": "Orbit-Nckrtl[bot]",
                    "github.event.sender.login": "ORBIT-NCKRTL[BOT]",
                    "github.event.pull_request.user.login": "Orbit-Nckrtl[bot]",
                },
            )),
            "orbit-mini-vm",
        )
        self.assertEqual(str(eval_github_expression(expr, push_base)), "orbit-mini-vm")

        # Negative cases -> xcode-27
        negatives = [
            ("flag missing (PR)", {k: v for k, v in pr_base.items() if k != "vars.ORBIT_MINI_VM_ENABLED"}),
            ("flag empty (PR)", pr_base | {"vars.ORBIT_MINI_VM_ENABLED": ""}),
            ("flag false (PR)", pr_base | {"vars.ORBIT_MINI_VM_ENABLED": "false"}),
            ("flag 1 (PR)", pr_base | {"vars.ORBIT_MINI_VM_ENABLED": "1"}),
            ("flag false (verified id PR)", verified_id_pr | {"vars.ORBIT_MINI_VM_ENABLED": "false"}),
            ("flag missing (verified id PR)", {k: v for k, v in verified_id_pr.items() if k != "vars.ORBIT_MINI_VM_ENABLED"}),
            ("flag false (push)", push_base | {"vars.ORBIT_MINI_VM_ENABLED": "false"}),
            ("flag missing (push)", {k: v for k, v in push_base.items() if k != "vars.ORBIT_MINI_VM_ENABLED"}),
            ("alternate repo (PR)", pr_base | {
                "github.repository": "other-org/orbit",
                "github.event.pull_request.head.repo.full_name": "other-org/orbit",
            }),
            ("alternate repo (verified id PR)", verified_id_pr | {
                "github.repository": "other-org/orbit",
                "github.event.pull_request.head.repo.full_name": "other-org/orbit",
            }),
            ("alternate repo (push)", push_base | {"github.repository": "other-org/orbit"}),
            ("fork repo name", pr_base | {"github.event.pull_request.head.repo.full_name": "outsider/orbit"}),
            ("fork repo name (verified id)", verified_id_pr | {"github.event.pull_request.head.repo.full_name": "outsider/orbit"}),
            ("deleted fork / missing head repo", {
                k: v for k, v in pr_base.items() if k != "github.event.pull_request.head.repo.full_name"
            }),
            ("deleted fork / missing head repo (verified id)", {
                k: v for k, v in verified_id_pr.items() if k != "github.event.pull_request.head.repo.full_name"
            }),
            ("outsider CONTRIBUTOR", pr_base | {"github.event.pull_request.author_association": "CONTRIBUTOR"}),
            ("outsider FIRST_TIME_CONTRIBUTOR", pr_base | {
                "github.event.pull_request.author_association": "FIRST_TIME_CONTRIBUTOR"
            }),
            ("outsider FIRST_TIMER", pr_base | {"github.event.pull_request.author_association": "FIRST_TIMER"}),
            ("outsider MANNEQUIN", pr_base | {"github.event.pull_request.author_association": "MANNEQUIN"}),
            ("outsider NONE", pr_base | {"github.event.pull_request.author_association": "NONE"}),
            ("missing author_association", {
                k: v for k, v in pr_base.items() if k != "github.event.pull_request.author_association"
            }),
            ("verified id wrong PR author id", verified_id_pr | {"github.event.pull_request.user.id": 18613262}),
            ("verified id absent PR author id", {k: v for k, v in verified_id_pr.items() if k != "github.event.pull_request.user.id"}),
            ("verified id zero PR author id", verified_id_pr | {"github.event.pull_request.user.id": 0}),
            ("verified id wrong actor_id", verified_id_pr | {"github.actor_id": "18613262"}),
            ("verified id leading-zero actor_id", verified_id_pr | {"github.actor_id": "018613261"}),
            ("verified id absent actor_id", {k: v for k, v in verified_id_pr.items() if k != "github.actor_id"}),
            ("verified id empty actor_id", verified_id_pr | {"github.actor_id": ""}),
            ("verified id different triggering_actor", verified_id_pr | {"github.triggering_actor": "other-human"}),
            ("verified id different actor and actor_id", verified_id_pr | {
                "github.actor": "other-human",
                "github.actor_id": "99999999",
                "github.triggering_actor": "other-human",
            }),
            ("verified id actor on other author PR", verified_id_pr | {
                "github.event.pull_request.user.login": "other-human",
                "github.event.pull_request.user.id": 99999999,
            }),
            ("arbitrary matching non-exception account", verified_id_pr | {
                "github.event.pull_request.user.id": 99999999,
                "github.actor_id": "99999999",
            }),
            ("verified id bot sender", verified_id_pr | {"github.event.sender.type": "Bot"}),
            ("verified id bot PR user type", verified_id_pr | {"github.event.pull_request.user.type": "Bot"}),
            ("verified id bot actor suffix", verified_id_pr | {
                "github.actor": "dependabot[bot]",
                "github.triggering_actor": "dependabot[bot]",
            }),
            ("verified id bot PR author suffix", verified_id_pr | {"github.event.pull_request.user.login": "dependabot[bot]"}),
            ("verified id pull_request_target", verified_id_pr | {"github.event_name": "pull_request_target"}),
            ("dependabot PR", pr_base | {
                "github.actor": "dependabot[bot]",
                "github.triggering_actor": "dependabot[bot]",
                "github.event.sender.type": "Bot",
                "github.event.pull_request.user.type": "Bot",
                "github.event.pull_request.user.login": "dependabot[bot]",
                "github.event.pull_request.author_association": "NONE",
            }),
            ("human re-running dependabot PR", pr_base | {
                "github.event.pull_request.user.type": "Bot",
                "github.event.pull_request.user.login": "dependabot[bot]",
            }),
            ("PR author user.type Bot without [bot] suffix", pr_base | {
                "github.event.pull_request.user.type": "Bot",
                "github.event.pull_request.user.login": "automation-app",
            }),
            ("PR author login [bot] with User type", pr_base | {
                "github.event.pull_request.user.login": "Dependabot[BOT]",
            }),
            ("bot actor on human PR", pr_base | {"github.actor": "github-actions[bot]"}),
            ("bot triggering_actor on human PR", pr_base | {"github.triggering_actor": "dependabot[bot]"}),
            ("bot sender.type on human PR", pr_base | {"github.event.sender.type": "Bot"}),
            ("dependabot push to main", push_base | {
                "github.actor": "dependabot[bot]",
                "github.triggering_actor": "dependabot[bot]",
                "github.event.sender.type": "Bot",
            }),
            ("bot actor push to main", push_base | {"github.actor": "github-actions[bot]"}),
            ("bot triggering_actor push to main", push_base | {"github.triggering_actor": "github-actions[bot]"}),
            ("bot sender.type push to main", push_base | {"github.event.sender.type": "Bot"}),
            ("merge_group", push_base | {
                "github.event_name": "merge_group",
                "github.ref": "refs/heads/gh-readonly-queue/main/pr-1",
            }),
            ("workflow_dispatch on main", push_base | {"github.event_name": "workflow_dispatch"}),
            ("pull_request_target", pr_base | {"github.event_name": "pull_request_target"}),
            ("schedule", push_base | {"github.event_name": "schedule"}),
            ("push to feature branch", push_base | {"github.ref": "refs/heads/feature"}),
            ("push tag", push_base | {"github.ref": "refs/tags/v1.0.0"}),
            ("missing actor", {k: v for k, v in pr_base.items() if k != "github.actor"}),
            ("missing triggering_actor", {k: v for k, v in pr_base.items() if k != "github.triggering_actor"}),
            ("missing sender.type", {k: v for k, v in push_base.items() if k != "github.event.sender.type"}),
            ("missing user.type", {k: v for k, v in pr_base.items() if k != "github.event.pull_request.user.type"}),
            ("missing user.login", {k: v for k, v in pr_base.items() if k != "github.event.pull_request.user.login"}),
            ("missing ref on push", {k: v for k, v in push_base.items() if k != "github.ref"}),
            ("official app bot flag false", official_app_bot_pr | {"vars.ORBIT_MINI_VM_ENABLED": "false"}),
            ("official app bot flag empty", official_app_bot_pr | {"vars.ORBIT_MINI_VM_ENABLED": ""}),
            ("official app bot flag 1", official_app_bot_pr | {"vars.ORBIT_MINI_VM_ENABLED": "1"}),
            ("official app bot flag missing", {k: v for k, v in official_app_bot_pr.items() if k != "vars.ORBIT_MINI_VM_ENABLED"}),
            ("official app bot alternate repo", official_app_bot_pr | {
                "github.repository": "other-org/orbit",
                "github.event.pull_request.head.repo.full_name": "other-org/orbit",
            }),
            ("official app bot fork PR", official_app_bot_pr | {
                "github.event.pull_request.head.repo.full_name": "outsider/orbit",
            }),
            ("official app bot missing head repo", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.event.pull_request.head.repo.full_name"
            }),
            ("official app bot push to main", push_base | {
                "github.actor": "orbit-nckrtl[bot]",
                "github.actor_id": "331678173",
                "github.triggering_actor": "orbit-nckrtl[bot]",
                "github.event.sender.type": "Bot",
                "github.event.sender.login": "orbit-nckrtl[bot]",
                "github.event.sender.id": 331678173,
            }),
            ("official app bot merge_group", official_app_bot_pr | {
                "github.event_name": "merge_group",
                "github.ref": "refs/heads/gh-readonly-queue/main/pr-153",
            }),
            ("official app bot workflow_dispatch", official_app_bot_pr | {"github.event_name": "workflow_dispatch"}),
            ("official app bot pull_request_target", official_app_bot_pr | {"github.event_name": "pull_request_target"}),
            ("official app bot schedule", official_app_bot_pr | {"github.event_name": "schedule"}),
            ("impersonator human named orbit-nckrtl", official_app_bot_pr | {
                "github.actor": "orbit-nckrtl",
                "github.actor_id": "99999999",
                "github.triggering_actor": "orbit-nckrtl",
                "github.event.sender.type": "User",
                "github.event.sender.login": "orbit-nckrtl",
                "github.event.sender.id": 99999999,
                "github.event.pull_request.user.type": "User",
                "github.event.pull_request.user.login": "orbit-nckrtl",
                "github.event.pull_request.user.id": 99999999,
            }),
            ("impersonator App ID 5011494 instead of bot user ID", official_app_bot_pr | {
                "github.actor_id": "5011494",
                "github.event.sender.id": 5011494,
                "github.event.pull_request.user.id": 5011494,
            }),
            ("impersonator installation ID 164772419 instead of bot user ID", official_app_bot_pr | {
                "github.actor_id": "164772419",
                "github.event.sender.id": 164772419,
                "github.event.pull_request.user.id": 164772419,
            }),
            ("impersonator bot login with wrong PR user.id", official_app_bot_pr | {"github.event.pull_request.user.id": 331678174}),
            ("impersonator bot login with missing PR user.id", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.event.pull_request.user.id"
            }),
            ("impersonator bot login with zero PR user.id", official_app_bot_pr | {"github.event.pull_request.user.id": 0}),
            ("impersonator bot login with wrong actor_id", official_app_bot_pr | {"github.actor_id": "331678174"}),
            ("impersonator bot login with leading-zero actor_id", official_app_bot_pr | {"github.actor_id": "0331678173"}),
            ("impersonator bot login with empty actor_id", official_app_bot_pr | {"github.actor_id": ""}),
            ("impersonator bot login with missing actor_id", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.actor_id"
            }),
            ("impersonator bot login with wrong sender.id", official_app_bot_pr | {"github.event.sender.id": 331678174}),
            ("impersonator bot login with missing sender.id", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.event.sender.id"
            }),
            ("impersonator bot ID with User PR user.type", official_app_bot_pr | {"github.event.pull_request.user.type": "User"}),
            ("impersonator bot ID with missing PR user.type", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.event.pull_request.user.type"
            }),
            ("impersonator bot ID with User sender.type", official_app_bot_pr | {"github.event.sender.type": "User"}),
            ("impersonator bot ID with missing sender.type", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.event.sender.type"
            }),
            ("impersonator bot ID with wrong PR user.login", official_app_bot_pr | {"github.event.pull_request.user.login": "dependabot[bot]"}),
            ("impersonator bot ID with wrong actor", official_app_bot_pr | {"github.actor": "dependabot[bot]"}),
            ("impersonator bot ID with wrong sender.login", official_app_bot_pr | {"github.event.sender.login": "dependabot[bot]"}),
            ("other bot renovate[bot] PR", official_app_bot_pr | {
                "github.actor": "renovate[bot]",
                "github.actor_id": "29139614",
                "github.triggering_actor": "renovate[bot]",
                "github.event.sender.login": "renovate[bot]",
                "github.event.sender.id": 29139614,
                "github.event.pull_request.user.login": "renovate[bot]",
                "github.event.pull_request.user.id": 29139614,
            }),
            ("other bot orbit-other[bot] PR", official_app_bot_pr | {
                "github.actor": "orbit-other[bot]",
                "github.actor_id": "331678999",
                "github.triggering_actor": "orbit-other[bot]",
                "github.event.sender.login": "orbit-other[bot]",
                "github.event.sender.id": 331678999,
                "github.event.pull_request.user.login": "orbit-other[bot]",
                "github.event.pull_request.user.id": 331678999,
            }),
            ("mismatched trigger: human re-running official app bot PR", official_app_bot_pr | {
                "github.triggering_actor": "nckrtl",
            }),
            ("mismatched trigger: other bot re-running official app bot PR", official_app_bot_pr | {
                "github.triggering_actor": "github-actions[bot]",
            }),
            ("mismatched trigger: missing triggering_actor on official app bot PR", {
                k: v for k, v in official_app_bot_pr.items() if k != "github.triggering_actor"
            }),
            ("mismatched trigger: human acting on official app bot PR", official_app_bot_pr | {
                "github.actor": "nckrtl",
                "github.actor_id": "18613261",
                "github.triggering_actor": "nckrtl",
                "github.event.sender.type": "User",
                "github.event.sender.login": "nckrtl",
                "github.event.sender.id": 18613261,
            }),
            ("mismatched trigger: official app bot acting on OWNER human PR", pr_base | {
                "github.actor": "orbit-nckrtl[bot]",
                "github.actor_id": "331678173",
                "github.triggering_actor": "orbit-nckrtl[bot]",
                "github.event.sender.type": "Bot",
                "github.event.sender.login": "orbit-nckrtl[bot]",
                "github.event.sender.id": 331678173,
            }),
            ("mismatched trigger: official app bot acting on verified human PR", verified_id_pr | {
                "github.actor": "orbit-nckrtl[bot]",
                "github.actor_id": "331678173",
                "github.triggering_actor": "orbit-nckrtl[bot]",
                "github.event.sender.type": "Bot",
                "github.event.sender.login": "orbit-nckrtl[bot]",
                "github.event.sender.id": 331678173,
            }),
            ("mismatched trigger: official app bot acting on dependabot PR", official_app_bot_pr | {
                "github.event.pull_request.user.login": "dependabot[bot]",
                "github.event.pull_request.user.id": 49699333,
            }),
            ("mismatched trigger: human sender on official app bot PR", official_app_bot_pr | {
                "github.event.sender.type": "User",
                "github.event.sender.login": "nckrtl",
                "github.event.sender.id": 18613261,
            }),
            ("empty metadata", {}),
        ]
        for label, ctx in negatives:
            with self.subTest(label):
                self.assertEqual(str(eval_github_expression(expr, ctx)), "xcode-27", label)

        # Boolean-only account_match and app_bot_match diagnostics agree with their guards.
        env_step = self.jobs["macos-agent"]["steps"][0]
        account_match_expr = env_step["env"]["ROUTE_PR_ACCOUNT_MATCH"]
        app_bot_match_expr = env_step["env"]["ROUTE_PR_APP_BOT_MATCH"]
        self.assertIn("account_match=${ROUTE_PR_ACCOUNT_MATCH:-unset}", env_step["run"])
        self.assertIn("app_bot_match=${ROUTE_PR_APP_BOT_MATCH:-unset}", env_step["run"])
        for env_key, env_expr in env_step["env"].items():
            self.assertTrue(env_key.startswith("ROUTE_"), env_key)
            for sample in (pr_base, verified_id_pr, official_app_bot_pr, push_base, {}):
                self.assertIsInstance(eval_github_expression(env_expr, sample), bool, (env_key, sample))
        self.assertIs(eval_github_expression(account_match_expr, verified_id_pr), True)
        for label, ctx in (
            ("non-exception PR", pr_base),
            ("official app bot PR", official_app_bot_pr),
            ("wrong PR author id", verified_id_pr | {"github.event.pull_request.user.id": 18613262}),
            ("absent PR author id", {k: v for k, v in verified_id_pr.items() if k != "github.event.pull_request.user.id"}),
            ("wrong actor_id", verified_id_pr | {"github.actor_id": "18613262"}),
            ("absent actor_id", {k: v for k, v in verified_id_pr.items() if k != "github.actor_id"}),
            ("different triggering_actor", verified_id_pr | {"github.triggering_actor": "other-human"}),
            ("push event", push_base),
            ("empty metadata", {}),
        ):
            with self.subTest(diagnostic=label):
                self.assertIs(eval_github_expression(account_match_expr, ctx), False, label)

        self.assertIs(eval_github_expression(app_bot_match_expr, official_app_bot_pr), True)
        for label, ctx in (
            ("human OWNER PR", pr_base),
            ("verified human PR", verified_id_pr),
            ("App ID 5011494", official_app_bot_pr | {
                "github.actor_id": "5011494",
                "github.event.sender.id": 5011494,
                "github.event.pull_request.user.id": 5011494,
            }),
            ("installation ID 164772419", official_app_bot_pr | {
                "github.actor_id": "164772419",
                "github.event.sender.id": 164772419,
                "github.event.pull_request.user.id": 164772419,
            }),
            ("wrong PR user.id", official_app_bot_pr | {"github.event.pull_request.user.id": 331678174}),
            ("wrong PR user.type", official_app_bot_pr | {"github.event.pull_request.user.type": "User"}),
            ("wrong PR user.login", official_app_bot_pr | {"github.event.pull_request.user.login": "dependabot[bot]"}),
            ("wrong actor", official_app_bot_pr | {"github.actor": "dependabot[bot]"}),
            ("wrong actor_id", official_app_bot_pr | {"github.actor_id": "331678174"}),
            ("leading-zero actor_id", official_app_bot_pr | {"github.actor_id": "0331678173"}),
            ("mismatched triggering_actor", official_app_bot_pr | {"github.triggering_actor": "nckrtl"}),
            ("wrong sender.type", official_app_bot_pr | {"github.event.sender.type": "User"}),
            ("wrong sender.login", official_app_bot_pr | {"github.event.sender.login": "dependabot[bot]"}),
            ("wrong sender.id", official_app_bot_pr | {"github.event.sender.id": 331678174}),
            ("missing sender.id", {k: v for k, v in official_app_bot_pr.items() if k != "github.event.sender.id"}),
            ("push event", push_base),
            ("empty metadata", {}),
        ):
            with self.subTest(app_bot_diagnostic=label):
                self.assertIs(eval_github_expression(app_bot_match_expr, ctx), False, label)

    def test_macos_agent_job_invariants_clt_toolchain_isolation_and_nonzero_tests(self):
        job = self.jobs["macos-agent"]
        self.assertNotIn("permissions", job)
        steps = job["steps"]
        by_name = {s.get("name"): s for s in steps if s.get("name")}

        # Checkout persists no credentials and cleans the workspace.
        checkout = next(s for s in steps if s.get("uses", "").startswith("actions/checkout@"))
        self.assertIs(checkout["with"]["persist-credentials"], False)
        self.assertIs(checkout["with"]["clean"], True)

        # First step enforces macOS 27 + SDK 27 and works with standalone CLT (no hard xcodebuild dep).
        env_step = steps[0]
        self.assertEqual(env_step["name"], "macOS 27 with its SDK")
        self.assertEqual(env_step.get("working-directory"), ".")
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()

            def write_stub(name, body):
                p = bin_dir / name
                p.write_text(f"#!/usr/bin/env bash\n{body}\n")
                p.chmod(p.stat().st_mode | stat.S_IXUSR)

            for label, os_ver, sdk_ver, xcodebuild_body, expect_rc in (
                ("standalone CLT on macOS 27", "27.0", "27.0", "exit 1", 0),
                ("full Xcode on macOS 27", "27.1", "27.0", "echo 'Xcode 27.0'", 0),
                ("wrong macOS major", "26.4", "27.0", "exit 1", 1),
                ("wrong SDK major", "27.0", "26.4", "exit 1", 1),
            ):
                write_stub("sw_vers", f'if [[ "$1" == "-productVersion" ]]; then echo "{os_ver}"; else echo "27A1"; fi')
                write_stub("xcrun", f'echo "{sdk_ver}"')
                write_stub("xcode-select", 'echo "/Library/Developer/CommandLineTools"')
                write_stub("xcodebuild", xcodebuild_body)
                env = {"PATH": f"{bin_dir}:/usr/bin:/bin"}
                proc = subprocess.run(["bash", "-c", env_step["run"]], env=env, capture_output=True, text=True)
                self.assertEqual(proc.returncode, expect_rc, (label, proc.stdout, proc.stderr))

        # VM isolation limits Cargo parallelism to 2, isolates target/tmp under /tmp, and cleans up.
        iso = by_name["Isolate Mini VM work and temp directories"]
        self.assertEqual(iso["if"], "runner.environment != 'github-hosted'")
        self.assertIn("CARGO_BUILD_JOBS=2", iso["run"])
        self.assertIn("CARGO_TARGET_DIR=", iso["run"])
        self.assertIn("TMPDIR=", iso["run"])
        self.assertIn("ORBIT_MINI_VM_WORK_DIR=", iso["run"])
        cleanup = by_name["Clean up Mini VM work and temp directories"]
        self.assertEqual(cleanup["if"], "always() && runner.environment != 'github-hosted' && env.ORBIT_MINI_VM_WORK_DIR != ''")
        self.assertIn('rm -rf -- "$work_root"', cleanup["run"])
        for runner_env, expect_iso in (("self-hosted", True), ("github-hosted", False), ("", True)):
            self.assertEqual(bool(eval_github_expression(iso["if"], {"runner.environment": runner_env})), expect_iso)
            self.assertEqual(
                bool(eval_github_expression(cleanup["if"], {
                    "runner.environment": runner_env,
                    "env.ORBIT_MINI_VM_WORK_DIR": "/tmp/om.12345678",
                })),
                expect_iso,
            )
            self.assertFalse(bool(eval_github_expression(cleanup["if"], {
                "runner.environment": runner_env,
                "env.ORBIT_MINI_VM_WORK_DIR": "",
            })))

        # Repo-pinned Rust 1.100.1 verified against rust-toolchain.toml.
        pin = re.search(r'channel = "([^"]+)"', (ROOT / "rust-toolchain.toml").read_text())[1]
        self.assertEqual(pin, "1.100.1")
        rust_step = by_name["Verify pinned Rust toolchain"]
        self.assertIn("rust-toolchain.toml", rust_step["run"])
        self.assertIn("rustup show active-toolchain", rust_step["run"])
        self.assertIn('rustc ${expected} ', rust_step["run"])

        # Both locked commands are present and nonzero macos:: passing tests are enforced.
        self.assertTrue(any(s.get("run") == "cargo check --locked --package orbit-agent" for s in steps))
        test_step = by_name["macOS security unit tests"]
        self.assertIn("cargo test --locked --package orbit-agent --bin orbit-agent macos::", test_step["run"])
        self.assertIn("(( passed > 0 ))", test_step["run"])
        awk_match = re.search(r"passed=\"\$\((awk .*?)\)\"", test_step["run"])
        self.assertIsNotNone(awk_match)
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "log"
            for sample, expected_count in (
                ("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 50 filtered out\n", "0"),
                ("test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out\n", "14"),
                ("test result: \x1b[32mok\x1b[0m. 5 passed; 0 failed; 0 ignored\n", "5"),
            ):
                log.write_text(sample)
                proc = subprocess.run(["bash", "-c", f'log="$1"; {awk_match.group(1)}', "_", str(log)],
                                      capture_output=True, text=True, check=True)
                self.assertEqual(proc.stdout.strip(), expected_count)

    def test_macos_agent_mini_vm_short_private_work_root(self):
        steps = {s.get("name"): s for s in self.jobs["macos-agent"]["steps"] if s.get("name")}
        iso, cleanup = steps["Isolate Mini VM work and temp directories"], steps["Clean up Mini VM work and temp directories"]
        self.assertTrue(cleanup["if"].startswith("always() && "))
        fixtures = []
        try:
            with tempfile.TemporaryDirectory() as sandbox:
                long_runner_temp = Path(sandbox) / "Users/runner/actions-runner/_work/_temp" / ("r" * 40)
                long_runner_temp.mkdir(parents=True)
                gh_env = Path(sandbox) / "github_env"
                gh_env.write_text("")
                sibling = Path(subprocess.check_output(["mktemp", "-d", "/tmp/om.XXXXXXXX"], text=True).strip())
                fixtures.append(sibling)

                setup = subprocess.run(["bash", "-c", iso["run"]], capture_output=True, text=True,
                                       env={"PATH": "/usr/bin:/bin", "RUNNER_TEMP": str(long_runner_temp), "GITHUB_ENV": str(gh_env)})
                self.assertEqual(setup.returncode, 0, (setup.stdout, setup.stderr))
                exported = dict(line.split("=", 1) for line in gh_env.read_text().splitlines() if "=" in line)
                work_dir = Path(exported["ORBIT_MINI_VM_WORK_DIR"])
                fixtures.append(work_dir)

                self.assertEqual(exported["CARGO_BUILD_JOBS"], "2")
                self.assertEqual(exported["CARGO_TARGET_DIR"], str(work_dir / "target"))
                self.assertEqual(exported["TMPDIR"], str(work_dir / "tmp"))
                self.assertRegex(str(work_dir), r"^/tmp/om\.[A-Za-z0-9]{8}$")
                self.assertFalse(work_dir.is_symlink())
                for d in (work_dir, work_dir / "target", work_dir / "tmp"):
                    self.assertEqual(stat.S_IMODE(os.lstat(d).st_mode), 0o700, d)
                self.assertGreater(len(f"{long_runner_temp}/tmp/.tmpXXXXXX/missing.sock".encode()), 103)
                self.assertLessEqual(len(f"/private{exported['TMPDIR']}/.tmpXXXXXX/missing.sock".encode()), 103)

                (work_dir / "target/artifact").write_text("x")
                (work_dir / "tmp/artifact").write_text("x")
                for val in (str(work_dir), str(work_dir), ""):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_MINI_VM_WORK_DIR": val})
                    self.assertEqual(res.returncode, 0, (val, res.stdout, res.stderr))
                self.assertFalse(work_dir.exists())
                self.assertTrue(sibling.is_dir())

                symlink = Path(subprocess.check_output(["mktemp", "-d", "/tmp/om.XXXXXXXX"], text=True).strip())
                symlink.rmdir()
                symlink.symlink_to(sibling)
                fixtures.append(symlink)
                for bad in ("/tmp", "/tmp/om.1234567", f"/tmp/om.12345678/../{sibling.name}", str(symlink)):
                    res = subprocess.run(["bash", "-c", cleanup["run"]], capture_output=True, text=True,
                                         env={"PATH": "/usr/bin:/bin", "ORBIT_MINI_VM_WORK_DIR": bad})
                    self.assertNotEqual(res.returncode, 0, (bad, res.stdout, res.stderr))
                    self.assertTrue(sibling.is_dir(), bad)
        finally:
            for p in fixtures:
                p.unlink(missing_ok=True) if (p.is_symlink() or p.is_file()) else shutil.rmtree(p, ignore_errors=True)

    def test_apple_jobs_run_on_macos_27_and_target_27(self):
        """Only the latest Apple releases: every GitHub-hosted Apple job runs on xcode-27 (GitHub's GA
        macOS 27 arm64 image) — with ci.yml's macos-agent opting into orbit-mini-vm only under its
        reviewed expression — checks that it got macOS 27 with the macOS 27 SDK, and keeps compiled
        caches to 27. The apps' minimums are 27.0."""
        for label in ("xcode-26", "xcode-27-large", "xcode-latest", "xcode-27 ", "orbit-mini-vm"):
            self.assertIsNone(HOSTED_RUNNER_RE.fullmatch(label), label)
        apple = []
        for path in sorted(WORKFLOWS.glob("*.yml")):
            for name, job in (load(path.name).get("jobs") or {}).items():
                runner = str(job.get("runs-on", ""))
                with self.subTest(f"{path.name} {name}"):
                    self.assertFalse(runner.startswith("macos-"), "Apple jobs run on xcode-27")
                    is_macos_agent = path.name == "ci.yml" and name == "macos-agent"
                    if is_macos_agent:
                        self.assertEqual(runner, MACOS_AGENT_MINI_VM_RUNS_ON)
                    elif runner != "xcode-27":
                        continue
                    apple.append(f"{path.name} {name}")
                    first = job["steps"][0]
                    self.assertEqual(first["name"], "macOS 27 with its SDK")
                    # It runs before checkout: never in a job's default folder, which does not exist yet.
                    self.assertEqual(first.get("working-directory"), ".")
                    self.assertIn('[[ "${os%%.*}" == 27 && "${sdk%%.*}" == 27 ]]', first["run"])
                    self.assertIn("xcrun --sdk macosx --show-sdk-version", first["run"])
                    for step in job["steps"]:
                        uses = step.get("uses", "")
                        if uses.startswith("Swatinem/rust-cache@"):
                            self.assertEqual(step["with"]["prefix-key"], "v0-rust-macos27")
                        if uses.startswith("actions/cache/restore@") and "Cargo" in step.get("name", ""):
                            key, prefix = step["with"]["key"], step["with"]["restore-keys"]
                            self.assertRegex(key, r"-(macos|ios)27-")
                            self.assertTrue(key.startswith(prefix), (key, prefix))
        self.assertEqual(apple, ["ci.yml macos-agent", "ci.yml release-agent-darwin", "conn-gpui-checks.yml macos",
                                 "conn-ios-checks.yml apple", "conn-server-release.yml macos",
                                 "conn-server-release.yml verify-signed", "macos-ipc.yml swift"])
        self.assertEqual(yaml.safe_load((ROOT / ".github/actionlint.yaml").read_text())["self-hosted-runner"]["labels"],
                         ["ubuntu-26.04", "xcode-27", "orbit-mini-vm"])
        ios = ROOT / "conn/apps/ios"
        self.assertEqual(yaml.safe_load((ios / "project.yml").read_text())["options"]["deploymentTarget"]["iOS"], "27.0")
        self.assertEqual(re.findall(r"IPHONEOS_DEPLOYMENT_TARGET = ([\d.]+);", (ios / "Conn.xcodeproj/project.pbxproj").read_text()),
                         ["27.0", "27.0"])
        for plist in ("conn/apps/gpui/scripts/bundle-app.sh", "conn/apps/gpui/scripts/dev-daily.sh",
                      "conn/apps/gpui/crates/conn-web/src/archive.rs", "conn/apps/server/tools/macos-app.sh"):
            self.assertEqual(re.findall(r"<key>LSMinimumSystemVersion</key><string>([\d.]+)</string>", (ROOT / plist).read_text()),
                             ["27.0"], plist)
        self.assertIn('minimum_system_version = "27.0"', (ROOT / "conn/apps/gpui/Dioxus.toml").read_text())
        for source in ("apps/macos/Package.swift", "apps/macos/scripts/test-ipc.sh"):
            self.assertEqual(re.findall(r"platforms: \[(.*)\]", (ROOT / source).read_text()), ['.macOS("27.0")'], source)

    def test_every_cache_restore_honours_cold(self):
        """A clean plan (CI definitions, the selector, an import, no base) restores no cache."""
        for name in ("conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml", "conn-ios-checks.yml"):
            for job_name, job in load(name)["jobs"].items():
                for step in job.get("steps", []):
                    uses = step.get("uses", "")
                    # The pinned CEF runtime is a download keyed by its pin, not build state.
                    if "CEF" in step.get("name", ""):
                        continue
                    if uses.startswith("actions/cache/restore@"):
                        with self.subTest(workflow=name, job=job_name):
                            self.assertIn("inputs.cold", step["if"])
                    if uses.startswith("actions/cache/save@"):
                        with self.subTest(workflow=name, job=job_name, save=True):
                            self.assertIn("!inputs.cold", step["if"])
        for job_name, job in self.jobs.items():
            for step in job.get("steps", []):
                if step.get("uses", "").startswith("Swatinem/rust-cache@"):
                    with self.subTest(job=job_name):
                        if job_name == "macos-agent":
                            self.assertEqual(
                                step.get("if"),
                                "needs.plan.outputs.clean != 'true' && runner.environment == 'github-hosted'",
                            )
                            for clean, runner_env, expect in (
                                ("false", "github-hosted", True),
                                ("", "github-hosted", True),
                                ("true", "github-hosted", False),
                                ("false", "self-hosted", False),
                                ("true", "self-hosted", False),
                                ("false", "", False),
                            ):
                                self.assertEqual(
                                    bool(eval_github_expression(step["if"], {
                                        "needs.plan.outputs.clean": clean,
                                        "runner.environment": runner_env,
                                    })),
                                    expect,
                                    (clean, runner_env),
                                )
                        else:
                            self.assertEqual(step.get("if"), "needs.plan.outputs.clean != 'true'")
            if "uses" in job and "cold" in ((load(job["uses"].rsplit("/", 1)[1])["on"]["workflow_call"] or {}).get("inputs") or {}):
                with self.subTest(job=job_name):
                    self.assertEqual(job["with"]["cold"], "${{ needs.plan.outputs.clean == 'true' }}")

    def test_conn_ios_reports_its_limit_and_reads_no_design_kit(self):
        workflow = load("conn-ios-checks.yml")
        text = (WORKFLOWS / "conn-ios-checks.yml").read_text()
        self.assertEqual(set(workflow["jobs"]), {"bindings", "apple", "checks"})
        self.assertEqual(set(workflow["jobs"]["checks"]["needs"]), {"bindings", "apple"})
        self.assertIn("GITHUB_STEP_SUMMARY", text)
        self.assertIn("Not proved here", text)
        self.assertIn("ios-bindings.sh --check", text)
        self.assertIn("designkit_free.py", text)
        # Nothing fetches or names a DesignKit checkout; only check_project.py does the path arithmetic.
        for job in workflow["jobs"].values():
            for step in job.get("steps", []):
                self.assertNotIn("design-kit", str(step.get("with", "")))
                self.assertNotIn("design-kit", step.get("run", "").replace("check_project.py", ""))
        self.assertEqual(text.count("actions/checkout@"), 2)

    def test_conn_workflows_read_conn_paths(self):
        for name in ("conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml", "conn-checks.yml",
                     "conn-ios-checks.yml"):
            text = (WORKFLOWS / name).read_text()
            with self.subTest(name):
                for folder in re.findall(r"(?:working-directory|manifest-path):\s*(\S+)", text):
                    if "${{" in folder or folder == ".":
                        continue
                    self.assertTrue(folder.startswith(("conn", "contracts", "crates/", "fixtures/")), folder)
                for line in re.findall(r"hashFiles\('([^']+)'\)", text):
                    self.assertTrue(line.startswith("conn/"), line)
                    self.assertTrue((ROOT / line).exists(), line)
        sparse = load("conn-server-checks.yml")["jobs"]["check"]["steps"][0]["with"]["sparse-checkout"]
        for entry in sparse.split():
            self.assertTrue((ROOT / entry.strip("/")).exists(), entry)
        # The release tools' runner rules read every workflow (workflows.test.mjs fails on a missing one).
        self.assertIn("/.github/workflows/", sparse.split())
        self.assertEqual([e for e in sparse.split() if e.startswith("/.github/")], ["/.github/workflows/"])

    def test_conn_cargo_runs_inside_its_workspace(self):
        # Cargo reads .cargo/config.toml and rustup reads rust-toolchain.toml from the current
        # directory upward, not from --manifest-path. A Conn cargo call at the repository root
        # loses conn/.cargo/config.toml (LIBSQLITE3_FLAGS=-DSQLITE_WITHOUT_ZONEMALLOC, which
        # sqlite_across_cef needs) and builds with Orbit's toolchain.
        for name in ("conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml", "conn-checks.yml",
                     "conn-ios-checks.yml"):
            document = load(name)
            top = document.get("defaults", {}).get("run", {}).get("working-directory")
            for job_name, job in document["jobs"].items():
                default = job.get("defaults", {}).get("run", {}).get("working-directory", top)
                for step in job.get("steps", []):
                    run = step.get("run", "")
                    if not re.search(r"(^|[\s;&|(])cargo\s", run):
                        continue
                    folder = step.get("working-directory", default) or "."
                    with self.subTest(name, job=job_name, step=step.get("name")):
                        self.assertTrue(folder.startswith(("conn", "contracts")) or re.match(r"\s*cd\s+\S*conn", run),
                                        f"cargo runs at {folder}")
                        self.assertNotRegex(run, r"--manifest-path\s+\S*conn/")

    def test_gateway_api_contract_and_contracts_jobs(self):
        document = load("conn-checks.yml")
        jobs = document["jobs"]
        self.assertIn("contracts", document["on"]["workflow_call"]["inputs"])
        api = {step.get("name"): step for step in jobs["api"]["steps"]}
        checker = api["Gateway API contract, served document to generated client"]
        # The hosted half: plain cargo (CI=true), no negative proofs, from the repository root.
        self.assertEqual((checker.get("working-directory"), checker["env"]), (".", {"CI": "true"}))
        self.assertIn("contracts/check-gateway-api.sh --no-negative", checker["run"])
        self.assertIn("pipefail", checker["run"])
        # contracts/ too: step 0 builds the exporter there with that workspace's pin.
        self.assertIn("for dir in . contracts conn conn/apps/server; do", api["Install the pinned toolchains"]["run"])
        self.assertIn("monorepo/check.py api-drift", api["Operations against docs/openapi.json (report)"]["run"])
        self.assertNotIn("--manifest-path crates/conn-gateway-api", (WORKFLOWS / "conn-checks.yml").read_text())
        steps = {step.get("name"): step for step in jobs["contracts"]["steps"]}
        self.assertEqual(jobs["contracts"]["if"], "inputs.contracts")
        self.assertIn("for dir in . contracts conn conn/apps/gpui conn/apps/server; do",
                      steps["Install the pinned toolchains"]["run"])
        for name in ("fmt", "clippy", "test"):
            self.assertEqual(steps[name]["working-directory"], "contracts", name)
        # The exporter's offline shape proofs: after the tests, the locked crates fetched first.
        names = list(steps)
        shape = steps["Exporter shape proofs (contracts/gateway-openapi/check-shape.sh)"]
        self.assertLess(names.index("test"), names.index(shape["name"]))
        self.assertEqual((shape["working-directory"], shape["env"]), ("contracts", {"CI": "true"}))
        self.assertLess(shape["run"].index("cargo fetch --locked"), shape["run"].index("gateway-openapi/check-shape.sh"))
        self.assertIn("pipefail", shape["run"])
        self.assertTrue((ROOT / "contracts/gateway-openapi/check-shape.sh").exists())
        self.assertIn("contracts/check_boundaries.py", steps["Cargo dependency boundaries"]["run"])
        self.assertIn("contracts/test_check_boundaries.py", steps["Boundary check unit tests"]["run"])
        self.assertIn("contracts", jobs["checks"]["needs"])
        self.assertIn('require "$CONTRACTS" "$WANT_CONTRACTS"', jobs["checks"]["steps"][0]["run"])
        # Every pin a step installs exists, and every folder a step names is real.
        for folder in (".", "conn", "conn/apps/server", "contracts", "conn/apps/gpui"):
            self.assertTrue((ROOT / folder / "rust-toolchain.toml").exists(), folder)
        for script in ("contracts/check-gateway-api.sh", "contracts/check_boundaries.py",
                       "contracts/test_check_boundaries.py"):
            self.assertTrue((ROOT / script).exists(), script)
        self.assertEqual(self.jobs["conn-checks"]["with"]["contracts"],
                         "${{ needs.plan.outputs.conn_contracts == 'true' }}")

    def test_the_typescript_contract_runs_in_the_panels_lane(self):
        document = load("conn-checks.yml")
        self.assertIn("typescript", document["on"]["workflow_call"]["inputs"])
        panels = document["jobs"]["panels"]
        self.assertIn("inputs.typescript", panels["if"])
        steps = {step.get("name"): step for step in panels["steps"]}
        step = steps["TypeScript bridge contract"]
        self.assertEqual(step["if"], "inputs.typescript")
        self.assertIn("monorepo/check.py typescript", step["run"])
        self.assertIn('CONN_BUN="$(command -v bun)"', step["run"])
        # The lane's pinned Bun and Node 24, installed before the step.
        order = [s.get("name") for s in panels["steps"]]
        bun = next(s for s in panels["steps"] if str(s.get("uses", "")).startswith("oven-sh/setup-bun@"))
        node = next(s for s in panels["steps"] if str(s.get("uses", "")).startswith("actions/setup-node@"))
        self.assertEqual(bun["with"]["bun-version-file"], "conn/apps/gpui/panels/tasks/package.json")
        self.assertEqual(str(node["with"]["node-version"]), "24")
        self.assertLess(max(panels["steps"].index(node), panels["steps"].index(bun)),
                        order.index("TypeScript bridge contract"))
        self.assertIn("inputs.typescript", document["jobs"]["checks"]["steps"][0]["env"]["WANT_PANELS"])
        self.assertEqual(self.jobs["conn-checks"]["with"]["typescript"],
                         "${{ needs.plan.outputs.conn_typescript == 'true' }}")

    def test_overlay_browser_tests_are_required_on_ubuntu_only(self):
        steps = {s.get("name"): s for s in load("conn-checks.yml")["jobs"]["panels"]["steps"]}
        step = steps["Annotation overlay browser tests"]
        self.assertEqual(step["working-directory"], "conn/apps/gpui")
        run = step["run"]
        self.assertIn("set -euo pipefail", run)
        self.assertIn("node --test crates/conn-panel-browser/src/overlay_browser_runner.test.mjs", run)
        self.assertIn('crates/conn-panel-browser/run-overlay-browser-tests.sh "$(command -v google-chrome)"', run)
        self.assertNotIn("browser_annotation_overlay.test.mjs", run)  # never the skipping form
        for script in ("run-overlay-browser-tests.sh", "src/overlay_browser_runner.test.mjs"):
            self.assertTrue((ROOT / "conn/apps/gpui/crates/conn-panel-browser" / script).exists(), script)
        # The hosted Mac runs check.sh --gpui-only, which leaves the browser tests to Ubuntu.
        self.assertIn("check.sh --gpui-only", (WORKFLOWS / "conn-gpui-checks.yml").read_text())
        check = (ROOT / "conn/apps/gpui/scripts/check.sh").read_text()
        self.assertIn('if [ "$GPUI_ONLY" -eq 1 ]; then\n  echo "skipped: required on Ubuntu', check)

    def test_conn_ios_swift_steps_use_the_projects_language_mode(self):
        # The default mode refuses Swift 6 syntax such as bare-slash regex literals
        # (Conn/MarkdownView.swift), so every swiftc call names the project's version.
        version = yaml.safe_load((ROOT / "conn/apps/ios/project.yml").read_text())["settings"]["base"]["SWIFT_VERSION"]
        major = str(version).split(".")[0]
        self.assertEqual(major, "6")
        steps = {s.get("name"): s for job in load("conn-ios-checks.yml")["jobs"].values() for s in job.get("steps", [])}
        self.assertIn(f"xcrun swiftc -parse -swift-version {major}", steps["Parse every Swift file"]["run"])
        swiftc = [s["run"] for s in steps.values() if "swiftc" in s.get("run", "")]
        self.assertGreaterEqual(len(swiftc), 2)
        for run in swiftc:
            self.assertIn(f"-swift-version {major}", run)

    def test_toolchain_pins_match_check_sh(self):
        pin = re.search(r'channel = "([^"]+)"', (ROOT / "conn/apps/server/rust-toolchain.toml").read_text())[1]
        for name in ("conn-server-checks.yml", "conn-server-ci.yml", "conn-gpui-checks.yml", "conn-checks.yml",
                     "conn-ios-checks.yml"):
            with self.subTest(name):
                self.assertEqual(load(name)["env"]["RUST_TOOLCHAIN"], pin)
        core = re.search(r'channel = "([^"]+)"', (ROOT / "conn/rust-toolchain.toml").read_text())[1]
        self.assertEqual(load("conn-ios-checks.yml")["env"]["RUST_TOOLCHAIN"], core)
        self.assertEqual(load("conn-server-release.yml")["env"]["RUST_TOOLCHAIN"], pin)
        check = (ROOT / "conn/apps/server/tools/check.sh").read_text()
        self.assertIn('"$root"/.github/workflows/conn-server-{ci,checks,release}.yml', check)
        self.assertFalse((ROOT / "conn/.github/workflows").exists())


if __name__ == "__main__":
    unittest.main()
